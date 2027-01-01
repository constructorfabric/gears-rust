//! The gateway's application services: authorization, admission, chain
//! validation, traversal orchestration — everything the gear itself owns.
//! Data lives behind the ports; no service here sees an entity or a
//! statement.

use std::collections::BTreeMap;
use std::sync::Arc;

use authz_resolver_sdk::pep::PolicyEnforcer;
use graph_storage_sdk::models::{
    DeleteEdgeOptions, DeleteOutcome, DeleteRequest, Direction, EdgeKey, EdgeRef,
    EdgeTraversalResponse, EdgeView, EdgesAmongRequest, GraphRevision, GtsTypeId, IngestOutcome,
    IngestRequest, ItemError, ItemFamily, NeighborhoodRequest, NodeCount, NodeEdgesRequest,
    NodeKey, NodeRow, NodeView, OnExisting, Page, ProjectionRequest, RegisteredType,
    RemainingBudget, SearchMode, SearchRequest, SearchResponse, TraversalResponse, TraverseRequest,
    TypeIdSet, TypeKind, TypeQuery, TypeRecord, TypeRegistration, TypeRegistrationOptions,
};
use graph_storage_sdk::plugin_api::{
    EdgesAmongQuery, GraphEngineV1, GraphStoreV1, NodeEdgesQuery, StoreCtx,
};
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;

use crate::config::{GraphStorageConfig, OperationClass, ValidatedConfig};
use crate::domain::authz::Call;
use crate::domain::diagnostics::logged;
use crate::domain::embedding;
use crate::domain::embedding::EmbeddingCoordinator;
use crate::domain::error::DomainError;
use crate::domain::metrics::{GraphMetrics, NoMetrics};
use crate::domain::offboarding::{FencedTenants, NoTenantDirectory, TenantDirectory, TenantState};
use crate::domain::traversal::{Retention, WalkPlan, WalkResult, walk};
use crate::domain::{admission, authz, identity, ontology};

mod observed;

/// Which deadline an authorized action runs under. Offboarding keeps the
/// interactive one: its calls only fence and report, and the worker that
/// deletes has its own step timeout.
fn class_of(action: &str) -> OperationClass {
    match action {
        authz::actions::WRITE | authz::actions::DELETE | authz::actions::PURGE => {
            OperationClass::Write
        }
        authz::actions::ADMIN => OperationClass::Admin,
        _ => OperationClass::Read,
    }
}

#[domain_model]
pub struct GraphServices {
    config: GraphStorageConfig,
    store: Arc<dyn GraphStoreV1>,
    engine: Arc<dyn GraphEngineV1>,
    enforcer: PolicyEnforcer,
    embedding: EmbeddingCoordinator,
    /// Asked before a tenant is fenced; refuses every offboarding until one
    /// is wired.
    tenants: Arc<dyn TenantDirectory>,
    /// The fenced tenants, which the request path checks instead of the
    /// store.
    fenced: Arc<FencedTenants>,
    /// Where each public operation's observation goes (`observed`).
    metrics: Arc<dyn GraphMetrics>,
}

/// One authorized call: the compiled scope plus the derived per-call context
/// pieces, kept together so `StoreCtx` construction cannot drift.
struct Authorized {
    tenant: uuid::Uuid,
    scope: AccessScope,
    /// Resolved once per request beside the scope, so every stage of that
    /// request stamps the same subject on the elements it writes.
    subject: graph_storage_sdk::models::Subject,
    /// The one absolute deadline this operation gets, opened where the
    /// operation was admitted.
    ///
    /// It lives here because `Authorized` is built exactly once per public
    /// call, and `store_ctx` may be built several times inside one. Starting
    /// the clock in `store_ctx` -- which is what this used to do -- gave a
    /// traversal a fresh ten seconds for its seed resolution and another ten
    /// for its hops, so "one absolute deadline per logical operation" was a
    /// deadline per store call, and a walk could outlive any number of them.
    budget: RemainingBudget,
}

impl GraphServices {
    /// Takes a [`ValidatedConfig`] for the same reason `PgGraphStore::new`
    /// does: the byte budgets and limits here are enforced at startup, and a
    /// construction path that skipped the check would run outside them
    /// silently.
    pub fn new(
        config: ValidatedConfig,
        store: Arc<dyn GraphStoreV1>,
        engine: Arc<dyn GraphEngineV1>,
        enforcer: PolicyEnforcer,
        embedding: EmbeddingCoordinator,
    ) -> Self {
        Self {
            config: config.into_inner(),
            store,
            engine,
            enforcer,
            embedding,
            tenants: Arc::new(NoTenantDirectory),
            fenced: Arc::new(FencedTenants::default()),
            metrics: Arc::new(NoMetrics),
        }
    }

    /// Record every public operation into `metrics`.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<dyn GraphMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Hold the fenced tenants in `fenced` rather than a set of its own: a
    /// test reads them again at once.
    #[must_use]
    pub fn with_fenced_tenants(mut self, fenced: Arc<FencedTenants>) -> Self {
        self.fenced = fenced;
        self
    }

    /// Wire the directory offboarding asks whether a tenant is deleted.
    #[must_use]
    pub fn with_tenant_directory(mut self, tenants: Arc<dyn TenantDirectory>) -> Self {
        self.tenants = tenants;
        self
    }

    #[must_use]
    pub fn config(&self) -> &GraphStorageConfig {
        &self.config
    }

    /// Authorize a call about a tenant that is not being offboarded: the
    /// fence refuses every operation for a fenced tenant, reads included,
    /// after the policy decided -- a caller the policy refuses learns nothing
    /// about the tenant, fenced or not.
    ///
    /// The fenced tenants come from memory ([`FencedTenants`]), not from the
    /// store: a fence made on another replica is honoured here about the
    /// set's refresh after it committed, and a write's own transaction checks
    /// the fence at commit whatever the set holds. A set too old to trust is
    /// read again here, and the call refused when that fails.
    ///
    /// A read without a named tenant keeps the policy's scope, a subtree
    /// included, so it could reach a child tenant that is being offboarded.
    /// When the scope reaches beyond the caller's own tenant, it loses the
    /// fenced tenants. A scope this gear cannot narrow in memory is checked
    /// against the store -- under that scope, so only tenants it reaches --
    /// and refused as fenced while it reaches a deletion under way; one that
    /// reaches none is served as it is.
    async fn authorize(
        &self,
        call: impl Into<Call<'_>>,
        resource: &authz_resolver_sdk::pep::ResourceType,
        action: &str,
    ) -> Result<Authorized, DomainError> {
        self.authorize_as(call, resource, action, class_of(action))
            .await
    }

    /// [`Self::authorize`] for an operation whose deadline is not the one its
    /// action implies: a dry run asks for `read` and does the work of the
    /// registration it previews.
    async fn authorize_as(
        &self,
        call: impl Into<Call<'_>>,
        resource: &authz_resolver_sdk::pep::ResourceType,
        action: &str,
        class: OperationClass,
    ) -> Result<Authorized, DomainError> {
        let call: Call<'_> = call.into();
        let named = call.tenant.is_some();
        let mut auth = self.authorize_any(call, resource, action, class).await?;
        // A store that does not offboard has fenced nobody.
        if !self.store.capabilities().offboarding {
            return Ok(auth);
        }
        let fenced = self.fenced.current(self.store.as_ref()).await?;
        if fenced.is_empty() {
            return Ok(auth);
        }
        if fenced.contains(&auth.tenant) {
            return Err(DomainError::TenantFenced {
                tenant: auth.tenant,
            });
        }
        if !named && action == authz::actions::READ && !authz::only(&auth.scope, auth.tenant) {
            if let Some(narrowed) = authz::without_tenants(&auth.scope, &fenced) {
                auth.scope = narrowed;
            } else {
                // A scope this gear cannot narrow in memory: the store says
                // which of the deletions under way it reaches, and a scope
                // that reaches one is refused until the deletion finishes.
                let running = self
                    .store
                    .fenced_tenants(&Self::store_ctx(&auth, None))
                    .await?;
                if let Some(&first) = running.first() {
                    return Err(DomainError::TenantFenced { tenant: first });
                }
            }
        }
        Ok(auth)
    }

    /// Authorize without the fence: for offboarding itself, which has to
    /// answer about a fenced tenant.
    async fn authorize_any(
        &self,
        call: impl Into<Call<'_>>,
        resource: &authz_resolver_sdk::pep::ResourceType,
        action: &str,
        class: OperationClass,
    ) -> Result<Authorized, DomainError> {
        let Call {
            ctx,
            tenant: target,
        } = call.into();
        // Before the policy call, which is itself work: a request whose
        // deadline is already gone should not spend a PDP round trip either.
        //
        // The deadline is the operation's class: a write or an administration
        // call may be configured longer than a read (`deadline_for`).
        //
        // This is the only place the clock starts, and the only place an
        // operation is refused for being out of time. Everything below --
        // the hop loop, the catalogue passes, the ingest item loops -- is a
        // chunk boundary inside an operation already admitted here. None of
        // them can abort a statement already issued to the server; that needs
        // a server-side bound toolkit-db does not offer yet (gears-rust
        // #4761).
        let budget = RemainingBudget::starting_now(self.config.deadline_for(class));
        if budget.is_exhausted() {
            return Err(DomainError::Deadline);
        }
        let scope = authz::scope_for(&self.enforcer, ctx, target, resource, action).await?;
        Ok(Authorized {
            // Every tenant-keyed path below follows this: rows, namespaces,
            // receipts, caps and the revision (gears-rust #5623).
            tenant: target.unwrap_or_else(|| ctx.subject_tenant_id()),
            scope,
            subject: graph_storage_sdk::models::Subject::from_security_context(ctx),
            budget,
        })
    }

    fn store_ctx<'a>(
        auth: &'a Authorized,
        snapshot: Option<&'a graph_storage_sdk::models::ReadSnapshot>,
    ) -> StoreCtx<'a> {
        StoreCtx {
            tenant: auth.tenant,
            scope: &auth.scope,
            subject: auth.subject.clone(),
            snapshot,
            budget: auth.budget,
            cancel: CancellationToken::new(),
        }
    }

    // --- tenant offboarding -------------------------------------------------

    /// Start offboarding `tenant`, or answer the one already under way.
    ///
    /// The tenant is named, and the policy must grant `offboard` on it as
    /// that tenant (`RootOnly`, as every named-tenant call). A tenant already
    /// fenced answers its record without asking the platform again: the
    /// fence is permanent, and the platform may have removed the tenant for
    /// good since. Otherwise the platform must say the tenant is deleted --
    /// the permission alone does not start a deletion that cannot be undone.
    /// The worker removes the rows; this call only fences.
    pub async fn offboard_tenant(
        &self,
        ctx: &toolkit_security::SecurityContext,
        tenant: uuid::Uuid,
        request: graph_storage_sdk::models::OffboardRequest,
    ) -> Result<graph_storage_sdk::models::TenantOffboarding, DomainError> {
        let auth = self
            .authorize_any(
                Call::in_tenant(ctx, tenant),
                &authz::tenant_resource(),
                authz::actions::OFFBOARD,
                OperationClass::Read,
            )
            .await?;
        // A store that does not offboard would accept nothing it could then
        // enforce: no fence on reads, no deletion. Refuse before asking the
        // platform.
        if !self.store.capabilities().offboarding {
            return Err(DomainError::Unsupported {
                what: "tenant offboarding".to_owned(),
            });
        }
        let store_ctx = Self::store_ctx(&auth, None);
        if let Some(record) = self.store.tenant_offboarding(&store_ctx).await? {
            self.fenced.add(tenant);
            return Ok(record);
        }
        self.confirm_deleted(ctx, tenant, auth.budget.remaining())
            .await?;
        let record = self
            .store
            .fence_tenant(&store_ctx, request.deletion_generation)
            .await?;
        // This replica's requests see the fence at once; the others at their
        // next read of the fenced tenants.
        self.fenced.add(tenant);
        tracing::info!(
            subject_id = %ctx.subject_id(),
            subject_tenant = %ctx.subject_tenant_id(),
            tenant = %tenant,
            deletion_generation = ?record.deletion_generation,
            "offboarding: the tenant is fenced and its graph will be removed"
        );
        Ok(record)
    }

    /// Go on only for a tenant the platform says is deleted.
    async fn confirm_deleted(
        &self,
        ctx: &toolkit_security::SecurityContext,
        tenant: uuid::Uuid,
        within: std::time::Duration,
    ) -> Result<(), DomainError> {
        match self.tenants.state(ctx, tenant, within).await? {
            TenantState::Deleted => Ok(()),
            TenantState::Live => {
                tracing::info!(
                    subject_id = %ctx.subject_id(),
                    tenant = %tenant,
                    "offboarding: refused, the platform has not marked the tenant deleted"
                );
                Err(DomainError::TenantNotDeleted { tenant })
            }
            TenantState::Unknown => {
                tracing::warn!(
                    subject_id = %ctx.subject_id(),
                    tenant = %tenant,
                    "offboarding: refused, the platform does not know the tenant; if it was \
                     removed for good, its graph here needs an operator"
                );
                Err(DomainError::TenantUnknown { tenant })
            }
        }
    }

    /// The tenant's offboarding record. `NotFound` when it was never
    /// offboarded, exactly as when the caller may not ask.
    pub async fn tenant_offboarding(
        &self,
        ctx: &toolkit_security::SecurityContext,
        tenant: uuid::Uuid,
    ) -> Result<graph_storage_sdk::models::TenantOffboarding, DomainError> {
        let auth = self
            .authorize_any(
                Call::in_tenant(ctx, tenant),
                &authz::tenant_resource(),
                authz::actions::OFFBOARD,
                OperationClass::Read,
            )
            .await?;
        // A store that does not offboard never offboarded the tenant.
        if !self.store.capabilities().offboarding {
            return Err(DomainError::NotFound);
        }
        self.store
            .tenant_offboarding(&Self::store_ctx(&auth, None))
            .await?
            .ok_or(DomainError::NotFound)
    }

    // --- ontology -----------------------------------------------------------

    pub async fn register_types(
        &self,
        call: impl Into<Call<'_>>,
        batch: Vec<TypeRegistration>,
    ) -> Result<Vec<TypeRecord>, DomainError> {
        let registered = self
            .register_types_with(call, batch, TypeRegistrationOptions::default())
            .await?;
        Ok(registered.into_iter().map(|item| item.record).collect())
    }

    /// What registering this batch *would* do: every verdict, no write.
    ///
    /// The most-asked question about a type is not "may I change it" but "what
    /// does this change cost me" — so this runs the identical code path with
    /// `dry_run`, which is the only way the answer cannot drift from the
    /// decision.
    pub async fn type_compatibility(
        &self,
        call: impl Into<Call<'_>>,
        batch: Vec<TypeRegistration>,
        revalidate: bool,
        migrations: Vec<graph_storage_sdk::models::MigrationSpec>,
    ) -> Result<Vec<RegisteredType>, DomainError> {
        self.register_types_with(
            call,
            batch,
            TypeRegistrationOptions {
                on_existing: OnExisting::Update,
                revalidate,
                dry_run: true,
                migrations,
            },
        )
        .await
    }

    /// The unmeasured body of [`Self::register_types_with`], which carries its contract.
    async fn register_types_with_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<Vec<RegisteredType>, DomainError> {
        let auth = self.authorize_registration(call, &batch, &options).await?;
        self.register_batch(&Self::store_ctx(&auth, None), batch, options)
            .await
    }

    /// The unmeasured body of [`Self::register_types_each`].
    ///
    /// The whole batch is tried first, in one transaction: usually nothing is
    /// refused, and then this costs what an atomic registration does. A
    /// refusal rolls it back, and each type is registered in a transaction of
    /// its own. A batch that reads or rewrites stored rows is not tried
    /// whole, so that no scan runs twice.
    async fn register_types_each_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<graph_storage_sdk::models::TypeRegistrationReport, DomainError> {
        if options.dry_run {
            return Err(DomainError::invalid(
                "a dry run reports every type already; it is not registered per type",
            ));
        }
        // About the call, not about one type, so checked before any type is.
        if let Some(twice) = ontology::duplicate_type_id(batch.iter().map(|r| r.type_id.as_str())) {
            return Err(DomainError::invalid(format!(
                "`{twice}` is registered twice in one batch"
            )));
        }
        if let Some(stray) = options
            .migrations
            .iter()
            .find(|spec| !batch.iter().any(|r| r.type_id == spec.type_id))
        {
            return Err(DomainError::invalid(format!(
                "a migration names `{}`, which this batch does not register",
                stray.type_id
            )));
        }
        let auth = self.authorize_registration(call, &batch, &options).await?;
        let store_ctx = Self::store_ctx(&auth, None);
        let mut report = graph_storage_sdk::models::TypeRegistrationReport::default();
        // Not the base ontology a first registration publishes along the way.
        let asked: std::collections::BTreeSet<String> =
            batch.iter().map(|r| r.type_id.clone()).collect();

        if !options.revalidate && options.migrations.is_empty() {
            match self
                .register_batch(&store_ctx, batch.clone(), options.clone())
                .await
            {
                Ok(registered) => {
                    report.registered = registered;
                    report
                        .registered
                        .retain(|item| asked.contains(&item.record.type_id));
                    return Ok(report);
                }
                // Of which type is found below; anything else ends the call.
                Err(error) => {
                    refusal(error)?;
                }
            }
        }
        for registration in batch {
            if store_ctx.budget.is_exhausted() {
                return Err(DomainError::Deadline);
            }
            let type_id = registration.type_id.clone();
            let own = TypeRegistrationOptions {
                migrations: options
                    .migration_for(&type_id)
                    .cloned()
                    .into_iter()
                    .collect(),
                ..options.clone()
            };
            match self
                .register_batch(&store_ctx, vec![registration], own)
                .await
            {
                // Without the base ontology published along the way: a base
                // type the caller sent is reported in its own turn.
                Ok(registered) => report.registered.extend(
                    registered
                        .into_iter()
                        .filter(|item| item.record.type_id == type_id),
                ),
                Err(error) => {
                    let (reason, message) = refusal(error)?;
                    report.refused.push(graph_storage_sdk::models::TypeRefusal {
                        type_id,
                        reason: reason.to_owned(),
                        message,
                    });
                }
            }
        }
        Ok(report)
    }

    /// Authorize a registration of `batch`, bound its size, and pin it to the
    /// one tenant it is about.
    async fn authorize_registration(
        &self,
        call: impl Into<Call<'_>>,
        batch: &[TypeRegistration],
        options: &TypeRegistrationOptions,
    ) -> Result<Authorized, DomainError> {
        let call: Call<'_> = call.into();
        // A dry run is a read, and asks for read. That is the reason it is its
        // own operation rather than a flag on registration (DESIGN § "Asking
        // what an edit costs is its own operation"): a producer team should be
        // able to learn whether a schema change would be admitted before it
        // asks an ontology administrator to make it, and a preview that
        // demanded the administrator's own permission -- and write access to
        // the rows besides -- answered only the people who least needed to ask.
        // Nothing is exposed that the same permissions do not already read: the
        // schemas through the type catalogue, the rows through node reads. It
        // writes nothing, which the dry-run cases on both surfaces hold.
        //
        // The deadline is not a permission: a preview does the work of the
        // registration, so it gets the registration's. Under a read's, a
        // preview could time out on a change that would have gone through.
        let (type_action, row_action) = if options.dry_run {
            (authz::actions::READ, authz::actions::READ)
        } else {
            (authz::actions::ADMIN, authz::actions::WRITE)
        };
        let auth = self
            .authorize_as(
                call,
                &authz::type_resource(),
                type_action,
                OperationClass::Admin,
            )
            .await?;
        admission::admit_registration(&self.config, batch, &options.migrations)?;
        // Reading the tenant's rows — and a migration *writes* them — is not
        // something ontology administration authorizes. The data decision is
        // asked for separately and the call is served under its scope: the
        // same scope ingest writes those rows with, which is what makes one
        // scope reach both the catalogue and the rows. A dry run only reads
        // them, even when it previews a migration.
        let auth = if options.revalidate || !options.migrations.is_empty() {
            self.authorize_as(
                call,
                &authz::node_resource(),
                row_action,
                OperationClass::Write,
            )
            .await?
        } else {
            auth
        };
        // A dry run is a read, whose scope may reach other tenants; it
        // previews a registration, which reads and writes one.
        let mut auth = auth;
        auth.scope = authz::pinned_to(&auth.scope, auth.tenant);
        Ok(auth)
    }

    /// Analyze a batch against its ancestors and hand it to the store, as one
    /// transaction.
    async fn register_batch(
        &self,
        store_ctx: &StoreCtx<'_>,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<Vec<RegisteredType>, DomainError> {
        // The base ontology is published per tenant on first use rather than
        // at boot: a tenant that never touches the graph gets no rows, and a
        // tenant created later still finds its ancestors. Every producer type
        // derives from a family, so without this the first registration fails
        // on an ancestor nobody registered.
        let batch = Self::with_base_ontology(store_ctx, self.store.as_ref(), batch).await?;

        // Resolve every ancestor schema — from the batch first (a batch may
        // carry a family and its producer type together), then from the
        // registered set — and analyze before anything persists.
        let in_batch: BTreeMap<&str, &serde_json::Value> = batch
            .iter()
            .map(|r| (r.type_id.as_str(), &r.schema))
            .collect();

        for registration in &batch {
            let chain = ontology::ancestors(&registration.type_id);
            let mut ancestor_values: Vec<serde_json::Value> = Vec::new();
            for ancestor in &chain[..chain.len().saturating_sub(1)] {
                if let Some(schema) = in_batch.get(ancestor.as_str()) {
                    ancestor_values.push((*schema).clone());
                } else {
                    let record = self
                        .store
                        .get_type(store_ctx, &ancestor.clone())
                        .await
                        .map_err(|error| match error {
                            graph_storage_sdk::plugin_api::GraphStoreError::NotFound => {
                                DomainError::invalid(format!(
                                    "type `{}`: ancestor `{ancestor}` is not registered and not in this batch",
                                    registration.type_id
                                ))
                            }
                            // An outage is not a verdict about the type.
                            other => other.into(),
                        })?;
                    ancestor_values.push(record.schema);
                }
            }
            let ancestor_refs: Vec<&serde_json::Value> = ancestor_values.iter().collect();
            if let Err(error) = ontology::analyze(
                &registration.type_id,
                &registration.schema,
                &ancestor_refs,
                usize::from(self.config.ontology_max_chain_depth),
            ) {
                // Stored byte-identical by an earlier build: the store
                // converges it (`infra/store/types.rs`, the same exception),
                // so it is not refused here first.
                let stored =
                    stored_type(self.store.as_ref(), store_ctx, &registration.type_id).await?;
                if stored.is_some_and(|record| record.schema == registration.schema) {
                    continue;
                }
                return Err(error);
            }
        }

        Ok(self
            .store
            .register_types_with(store_ctx, batch, options)
            .await?)
    }

    /// Prepend whichever base-ontology schemas this tenant is missing.
    ///
    /// Idempotent by construction: a schema already registered byte-identical
    /// converges, and the base documents are compiled into the binary, so two
    /// gears of the same version cannot disagree about them.
    async fn with_base_ontology(
        store_ctx: &StoreCtx<'_>,
        store: &dyn GraphStoreV1,
        batch: Vec<TypeRegistration>,
    ) -> Result<Vec<TypeRegistration>, DomainError> {
        // A base schema the caller sent itself is already in the batch, and
        // prepending it too would make the gear hand the store the same
        // identifier twice — one act naming a type twice, which the store
        // refuses. Producers that mirror the base ontology do send them, and
        // so does the conformance suite.
        let carried: std::collections::BTreeSet<&str> = batch
            .iter()
            .map(|registration| registration.type_id.as_str())
            .collect();
        let mut prefix: Vec<TypeRegistration> = Vec::new();
        for (type_id, raw) in ontology::BASE_SCHEMAS {
            if carried.contains(type_id) {
                continue;
            }
            if stored_type(store, store_ctx, type_id).await?.is_some() {
                continue;
            }
            let schema = serde_json::from_str(raw).map_err(|error| {
                DomainError::internal(format!("base schema `{type_id}` does not parse: {error}"))
            })?;
            prefix.push(TypeRegistration {
                type_id: type_id.to_owned(),
                schema,
            });
        }
        if prefix.is_empty() {
            return Ok(batch);
        }
        // The caller's types come after their ancestors, in one batch, so the
        // whole publication is as atomic as the registration it enables.
        prefix.extend(batch);
        Ok(prefix)
    }

    /// Readiness, per capability, in the shape DESIGN § Readiness Matrix
    /// specifies (`fr-readiness`).
    ///
    /// Unauthenticated on purpose: the matrix leaves the health endpoints
    /// available precisely when the authorization resolver is the thing that
    /// is down, so this method takes no `SecurityContext` and touches no
    /// tenant data — it reports capabilities, never content.
    ///
    /// Rows the matrix specifies and this iteration does not ship are reported
    /// `not_implemented` with the deviation that records why. That is the
    /// difference between a readiness surface and a green light: an operator
    /// can see that dynamic indexes are not degraded but absent, and that
    /// nothing will ever flip them healthy in this build.
    pub async fn readiness(&self) -> graph_storage_sdk::models::Readiness {
        use graph_storage_sdk::models::{
            AUTHZ, ComponentReadiness as Row, DYNAMIC_INDEXES, EMBEDDING_PROVIDER, EMBEDDING_SPACE,
            GRAPH_ENGINE, METRIC_ANNOTATION, Readiness, ReadinessState as State,
            TENANT_RECONCILIATION, TYPES_REGISTRY,
        };

        let mut rows = self.store.probe_readiness().await;

        // The provider answers for itself, from what the last real exchange
        // showed rather than from a probe of its own: this endpoint is
        // anonymous and polled on a schedule, and asking a remote provider
        // costs the deployment a billable inference request every time.
        // A provider that cannot say it is healthy degrades the paths that
        // need it and nothing else.
        //
        // The provider's own error stays in the operator log. It names an
        // endpoint -- a remote provider's host, port and path -- and the
        // transport's view of why it failed, and this route answers anyone
        // who can reach it.
        match self.embedding.health().await {
            Ok(()) => rows.push(Row::healthy(EMBEDDING_PROVIDER)),
            Err(error) => {
                tracing::warn!(
                    error = %logged(&error),
                    "readiness: the embedding provider reports itself unavailable"
                );
                rows.push(Row::new(
                    EMBEDDING_PROVIDER,
                    State::Degraded,
                    "the embedding provider reports itself unavailable; the reason is in the \
                     gear's log",
                    "ingest with `embed=true`, and the vector arm of search",
                    "automatic on provider recovery; vectors missed meanwhile are stale by input \
                     hash and re-embedded by the normal path",
                ));
            }
        }

        // The identity row is `unhealthy` and the gear stays ready — the one
        // place the matrix's row and its aggregate rule disagree, resolved in
        // favour of the row (DESIGN § Readiness Matrix).
        rows.push(match self.embedding.active_epoch() {
            Some(_) => Row::healthy(EMBEDDING_SPACE),
            None => Row::new(
                EMBEDDING_SPACE,
                State::Unhealthy,
                "stored vectors belong to a space the active provider is not",
                "vector and hybrid search (`failed_precondition` / `EMBEDDING_SPACE_MISMATCH`)",
                "re-embed to the active space; the identity match restores the capability at \
                 cutover",
            ),
        });

        // The built-in engine is the only one in this deployment, and a
        // capability it declares absent is the contract working rather than a
        // fault: the matrix's degraded and unhealthy rows are about *external*
        // plugins — a stale projection, an unprovable cursor, a selector that
        // matched nothing. There is nothing here to be stale.
        rows.push(Row::healthy(GRAPH_ENGINE));

        // What the matrix specifies and this build does not have. Named, so
        // the absence is a fact an operator reads rather than one they infer.
        rows.push(Row::new(
            AUTHZ,
            State::NotImplemented,
            "the resolver is consulted per request and fails closed, but it is not probed \
             here: the platform PEP publishes no health surface",
            "nothing that is not already failing closed",
            "a platform health surface for the PEP",
        ));
        rows.push(Row::new(
            TYPES_REGISTRY,
            State::NotImplemented,
            "this iteration reaches the registry only at publication, not per request, so \
             there is no runtime dependency to probe",
            "nothing",
            "a runtime dependency on the registry, when the verdict is delegated to it",
        ));
        rows.push(Row::new(
            DYNAMIC_INDEXES,
            State::NotImplemented,
            "the index-activation lifecycle is not built; a declared path is \
             filterable as soon as it is declared, served by the static payload GIN",
            "nothing, and that is the gap: nothing rejects a filter for an index that is \
             still building, because no index is ever built",
            "the DDL surface a gear may call (gears-rust #4721) and the lifecycle above it",
        ));
        rows.push(Row::new(
            TENANT_RECONCILIATION,
            State::NotImplemented,
            "tenant offboarding is not built, so no deletion generation is tracked or \
             reconciled",
            "nothing",
            "the offboarding protocol",
        ));
        rows.push(Row::new(
            METRIC_ANNOTATION,
            State::NotImplemented,
            "metric annotation is not built; projections carry no annotations to be \
             missing",
            "nothing",
            "the analytics gear's annotation surface",
        ));

        Readiness::of(rows)
    }

    /// The unmeasured body of [`Self::list_source_namespaces`], which carries its contract.
    async fn list_source_namespaces_unobserved(
        &self,
        call: impl Into<Call<'_>>,
    ) -> Result<Vec<graph_storage_sdk::models::SourceNamespaceOwner>, DomainError> {
        let auth = self
            .authorize(call, &authz::type_resource(), authz::actions::READ)
            .await?;
        Ok(self
            .store
            .list_source_namespaces(&Self::store_ctx(&auth, None))
            .await?)
    }

    /// The unmeasured body of [`Self::transfer_source_namespace`], which carries its contract.
    async fn transfer_source_namespace_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        namespace: &str,
        owner_principal: &str,
    ) -> Result<graph_storage_sdk::models::SourceNamespaceOwner, DomainError> {
        // Authorization first, before either shape check, as every other
        // method on this type does. The order is part of what a caller can
        // observe: one without ADMIN used to get `400 invalid_argument` for a
        // malformed namespace and `404` for a well-formed one, and could read
        // the format rule out of that difference without ever being allowed to
        // call this. The rule is published, so little leaks -- but this file
        // spends real care elsewhere on answers that do not vary with what the
        // caller has no business knowing, and this sat one call away from it.
        let auth = self
            .authorize(call, &authz::type_resource(), authz::actions::ADMIN)
            .await?;
        admission::admit_identifier(&self.config, "namespace", namespace)?;
        admission::admit_identifier(&self.config, "owner_principal", owner_principal)?;

        // The namespace arrives as a path segment rather than out of a
        // payload, so `ownership::namespace_of`'s refusal never sees it -- and
        // this is the one route that writes a registry row for a namespace
        // nobody has written under yet. A row keyed by something no payload
        // can produce would sit in the registry and in every listing of it,
        // owned by someone and matching nothing.
        if namespace.trim() != namespace
            || namespace.trim().is_empty()
            || namespace.chars().any(char::is_control)
        {
            return Err(DomainError::InvalidQuery {
                message: "the namespace is compared to a node's `payload.source.system` exactly, \
                          so it cannot carry surrounding whitespace or control characters"
                    .to_owned(),
            });
        }

        // The registry is only useful because the owner it holds is the exact
        // string a writer presents, and a writer's never carries surrounding
        // whitespace or a control character. Storing one that does reports a
        // successful transfer and leaves the namespace writable by nobody,
        // until an administrator notices and transfers again. Refused rather
        // than trimmed: the administrator asked for a specific principal and
        // is owed either that one or an error.
        //
        // Here rather than in a store, because every store answers the same
        // registry contract and the fake one must refuse what PostgreSQL
        // refuses.
        if !crate::domain::ownership::is_canonical_principal(owner_principal) {
            return Err(DomainError::InvalidQuery {
                message: "the principal is compared to the writer's exactly, so it cannot \
                          carry surrounding whitespace or control characters"
                    .to_owned(),
            });
        }

        Ok(self
            .store
            .transfer_source_namespace(&Self::store_ctx(&auth, None), namespace, owner_principal)
            .await?)
    }

    /// The unmeasured body of [`Self::get_type`], which carries its contract.
    async fn get_type_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        type_id: &GtsTypeId,
    ) -> Result<TypeRecord, DomainError> {
        let auth = self
            .authorize(call, &authz::type_resource(), authz::actions::READ)
            .await?;
        admission::admit_identifier(&self.config, "type_id", type_id)?;
        Ok(self
            .store
            .get_type(&Self::store_ctx(&auth, None), type_id)
            .await?)
    }

    /// The unmeasured body of [`Self::list_types`], which carries its contract.
    async fn list_types_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        query: TypeQuery,
    ) -> Result<Page<TypeRecord>, DomainError> {
        let auth = self
            .authorize(call, &authz::type_resource(), authz::actions::READ)
            .await?;
        admission::admit_type_query(&self.config, &query)?;
        Ok(self
            .store
            .list_types(&Self::store_ctx(&auth, None), query)
            .await?)
    }

    // --- ingest --------------------------------------------------------------

    /// The unmeasured body of [`Self::ingest`], which carries its contract.
    async fn ingest_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        mut request: IngestRequest,
    ) -> Result<IngestOutcome, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::WRITE)
            .await?;
        admission::normalize_ingest(&mut request);
        admission::admit_ingest(&self.config, &request, &mut |element, bytes| {
            self.metrics.payload(element, bytes);
        })?;

        let store_ctx = Self::store_ctx(&auth, None);
        let records = self.validate_batch(&store_ctx, &request).await?;

        // Composed and embedded *before* the transaction, as DESIGN's ingest
        // sequence has it (step 5, ahead of step 6). It costs one extra read:
        // what the store already holds of each node's vector, so a node whose
        // text has not changed is not embedded again (`GraphStoreV1::embedding_state`). Validation
        // already resolved every type record, so each node's `vector_search`
        // trait is in hand.
        let embed = request.options.embed.unwrap_or(true);
        let current = if embed && self.embedding.active_epoch().is_some() {
            let keys: Vec<String> = request.nodes.iter().map(|n| n.node_key.clone()).collect();
            self.store.embedding_state(&store_ctx, &keys).await?
        } else {
            Vec::new()
        };
        let plan = self
            .embedding
            .plan(
                &request.nodes,
                embed,
                |node| embedding::declared_paths(&records, node),
                &current,
                store_ctx.budget,
                store_ctx.cancel.clone(),
            )
            .await?;
        let plan = graph_storage_sdk::plugin_api::EmbeddingPlan {
            epoch: self.embedding.active_epoch(),
            nodes: plan,
        };

        Ok(self.store.ingest(&store_ctx, request, plan).await?)
    }

    /// Chain-validate every item, reporting **all** violations in one answer.
    ///
    /// Returns the resolved type records, because the caller needs the same
    /// ones the validation walked: re-fetching them to read one trait would
    /// be a second round trip per distinct type for information already held.
    async fn validate_batch(
        &self,
        store_ctx: &StoreCtx<'_>,
        request: &IngestRequest,
    ) -> Result<BTreeMap<String, TypeRecord>, DomainError> {
        let mut records: BTreeMap<String, TypeRecord> = BTreeMap::new();
        let mut validators: BTreeMap<String, ontology::ChainValidator> = BTreeMap::new();
        let mut errors: Vec<ItemError> = Vec::new();

        let mut distinct: Vec<&str> = request
            .nodes
            .iter()
            .map(|n| n.type_id.as_str())
            .chain(request.edges.iter().map(|e| e.type_id.as_str()))
            .collect();
        distinct.sort_unstable();
        distinct.dedup();

        for type_id in distinct {
            if let Ok(record) = self.store.get_type(store_ctx, &type_id.to_owned()).await {
                let mut chain: Vec<(String, serde_json::Value)> =
                    vec![(record.type_id.clone(), record.schema.clone())];
                for ancestor in ontology::ancestors(type_id) {
                    if ancestor == type_id {
                        continue;
                    }
                    if let Ok(parent) = self.store.get_type(store_ctx, &ancestor).await {
                        chain.push((parent.type_id.clone(), parent.schema));
                    }
                }
                let validator = ontology::ChainValidator::compile(&record.schema, chain)?;
                validators.insert(type_id.to_owned(), validator);
                records.insert(type_id.to_owned(), record);
            } else {
                // Reported per item below, so the producer sees which
                // items named the unknown type.
            }
        }

        for (index, node) in request.nodes.iter().enumerate() {
            let Some(record) = records.get(&node.type_id) else {
                errors.push(ItemError {
                    index,
                    family: ItemFamily::Node,
                    gts_type: Some(node.type_id.clone()),
                    pointer: None,
                    message: "type is not registered".into(),
                });
                continue;
            };
            Self::check_node_item(index, node, record, &validators, &mut errors);
        }

        for (index, edge) in request.edges.iter().enumerate() {
            let Some(record) = records.get(&edge.type_id) else {
                errors.push(ItemError {
                    index,
                    family: ItemFamily::Edge,
                    gts_type: Some(edge.type_id.clone()),
                    pointer: None,
                    message: "type is not registered".into(),
                });
                continue;
            };
            Self::check_edge_item(index, edge, record, &validators, &mut errors);
        }

        if errors.is_empty() {
            Ok(records)
        } else {
            Err(DomainError::Validation { items: errors })
        }
    }

    fn check_node_item(
        index: usize,
        node: &graph_storage_sdk::models::NodeSpec,
        record: &TypeRecord,
        validators: &BTreeMap<String, ontology::ChainValidator>,
        errors: &mut Vec<ItemError>,
    ) {
        let mut push = |pointer: Option<String>, message: String| {
            errors.push(ItemError {
                index,
                family: ItemFamily::Node,
                gts_type: Some(node.type_id.clone()),
                pointer,
                message,
            });
        };

        if record.kind != TypeKind::Node {
            push(
                None,
                format!(
                    "`{}` is a {} type, not a node type",
                    node.type_id,
                    record.kind.as_str()
                ),
            );
            return;
        }
        if record.is_abstract {
            push(None, "abstract types cannot be instantiated".into());
            return;
        }
        match record.effective_traits.family.as_deref() {
            Some("phantom") => {
                push(
                    None,
                    "phantom nodes are created by the gear, never ingested directly".into(),
                );
                return;
            }
            Some("reference") => {
                // An absent or incomplete `source` is reported by the chain
                // validator below, naming the member it misses.
                if let Some(complaint) =
                    identity::reference_key_complaint(&node.node_key, node.payload.as_ref())
                {
                    push(Some("/id".into()), complaint);
                }
            }
            _ => {}
        }

        // The instance validated is the producer-authored document only. The
        // gear-assigned envelope -- tenant, timestamps, subjects, tombstone,
        // revision -- is described by the API schema and is deliberately not
        // part of the GTS type (DESIGN § API element envelope).
        let mut instance = serde_json::json!({
            "node_key": node.node_key,
            "type": node.type_id,
        });
        if let Some(name) = &node.name {
            instance["name"] = serde_json::json!(name);
        }
        if let Some(payload) = &node.payload {
            instance["payload"] = payload.clone();
        }
        if let Some(validator) = validators.get(&node.type_id) {
            for (pointer, message) in validator.validate(&instance) {
                push(Some(pointer), message);
            }
        }
    }

    fn check_edge_item(
        index: usize,
        edge: &graph_storage_sdk::models::EdgeSpec,
        record: &TypeRecord,
        validators: &BTreeMap<String, ontology::ChainValidator>,
        errors: &mut Vec<ItemError>,
    ) {
        let mut push = |pointer: Option<String>, message: String| {
            errors.push(ItemError {
                index,
                family: ItemFamily::Edge,
                gts_type: Some(edge.type_id.clone()),
                pointer,
                message,
            });
        };

        if record.kind != TypeKind::Edge {
            push(
                None,
                format!(
                    "`{}` is a {} type, not an edge type",
                    edge.type_id,
                    record.kind.as_str()
                ),
            );
            return;
        }
        if record.is_abstract {
            push(None, "abstract types cannot be instantiated".into());
            return;
        }

        // The edge base declares no key: `edge_key` is derived by the gear
        // from the type, the endpoints and the discriminator, so it is
        // envelope rather than body and is not offered for validation.
        let mut instance = serde_json::json!({
            "type": edge.type_id,
            "src_node_key": edge.src_node_key,
            "dst_node_key": edge.dst_node_key,
        });
        if let Some(discriminator) = &edge.discriminator {
            instance["discriminator"] = serde_json::json!(discriminator);
        }
        if let Some(payload) = &edge.payload {
            instance["payload"] = payload.clone();
        }
        if let Some(validator) = validators.get(&edge.type_id) {
            for (pointer, message) in validator.validate(&instance) {
                push(Some(pointer), message);
            }
        }
    }

    // --- deletes -------------------------------------------------------------

    /// The unmeasured body of [`Self::delete_node`], which carries its contract.
    async fn delete_node_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        node_key: &NodeKey,
    ) -> Result<DeleteOutcome, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::DELETE)
            .await?;
        admission::admit_identifier(&self.config, "node_key", node_key)?;
        Ok(self
            .store
            .soft_delete(
                &Self::store_ctx(&auth, None),
                DeleteRequest::Node(node_key.clone()),
            )
            .await?)
    }

    /// The unmeasured body of [`Self::purge_node`], which carries its contract.
    async fn purge_node_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        node_key: &NodeKey,
        options: graph_storage_sdk::models::PurgeOptions,
    ) -> Result<graph_storage_sdk::models::PurgeOutcome, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::PURGE)
            .await?;
        admission::admit_identifier(&self.config, "node_key", node_key)?;
        Ok(self
            .store
            .purge_node(&Self::store_ctx(&auth, None), node_key.clone(), options)
            .await?)
    }

    /// The unmeasured body of [`Self::purge_scope`], which carries its contract.
    ///
    /// It stops when the scope is empty (`complete`) or when the operation's
    /// remaining deadline no longer holds twice the slowest batch so far, so
    /// a batch is never started that the deadline would cut. A deadline
    /// reached inside a batch after earlier ones committed answers what was
    /// removed, not `deadline_exceeded`: those rows are gone either way, and
    /// the next call continues from what is left.
    async fn purge_scope_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        request: graph_storage_sdk::models::PurgeScopeRequest,
    ) -> Result<graph_storage_sdk::models::PurgeScopeOutcome, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::PURGE)
            .await?;
        admission::admit_identifier(&self.config, "attribute", &request.attribute)?;
        match &request.value {
            serde_json::Value::String(value) => {
                admission::admit_identifier(&self.config, "value", value)?;
            }
            serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
            _ => {
                return Err(DomainError::invalid(
                    "a scope's value is a string, a number or a boolean",
                ));
            }
        }
        let ctx = Self::store_ctx(&auth, None);
        let mut total: Option<graph_storage_sdk::models::PurgeScopeOutcome> = None;
        let mut slowest = std::time::Duration::ZERO;
        loop {
            let started = std::time::Instant::now();
            let batch = match self
                .store
                .purge_scope_batch(
                    &ctx,
                    &request.attribute,
                    &request.value,
                    self.config.offboarding_batch,
                )
                .await
            {
                Ok(batch) => batch,
                // Lost to a concurrent write or out of time: a repeat goes on
                // from here, and what is gone already is reported.
                Err(
                    graph_storage_sdk::plugin_api::GraphStoreError::Deadline
                    | graph_storage_sdk::plugin_api::GraphStoreError::Serialization,
                ) if total.is_some() => {
                    break;
                }
                Err(error) => return Err(error.into()),
            };
            slowest = slowest.max(started.elapsed());
            let sum = total.get_or_insert(graph_storage_sdk::models::PurgeScopeOutcome {
                revision: batch.revision,
                purged_nodes: 0,
                purged_edges: 0,
                complete: false,
            });
            sum.revision = batch.revision;
            sum.purged_nodes += batch.purged_nodes;
            sum.purged_edges += batch.purged_edges;
            sum.complete = batch.complete;
            if batch.complete || auth.budget.remaining() < slowest.saturating_mul(2) {
                break;
            }
        }
        total.ok_or(DomainError::Deadline)
    }

    /// The unmeasured body of [`Self::delete_edge`], which carries its contract.
    async fn delete_edge_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        edge_key: &EdgeKey,
        options: DeleteEdgeOptions,
    ) -> Result<DeleteOutcome, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::DELETE)
            .await?;
        admission::admit_identifier(&self.config, "edge_key", edge_key)?;
        let request = match options.expected_version {
            None => DeleteRequest::Edge(edge_key.clone()),
            Some(expected_version) if expected_version >= 1 => DeleteRequest::EdgeAtVersion {
                edge_key: edge_key.clone(),
                expected_version,
            },
            Some(other) => {
                return Err(DomainError::invalid(format!(
                    "expected_version {other}: an edge to delete has a version of 1 or more"
                )));
            }
        };
        Ok(self
            .store
            .soft_delete(&Self::store_ctx(&auth, None), request)
            .await?)
    }

    // --- reads ---------------------------------------------------------------

    /// The unmeasured body of [`Self::get_node`], which carries its contract.
    async fn get_node_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        node_key: &NodeKey,
        adjacency_limit: Option<u32>,
    ) -> Result<NodeView, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_identifier(&self.config, "node_key", node_key)?;
        let limit = admission::admit_adjacency_limit(&self.config, adjacency_limit)?;
        Ok(self
            .store
            .get_node(&Self::store_ctx(&auth, None), node_key, limit)
            .await?)
    }

    /// The unmeasured body of [`Self::get_nodes`], which carries its contract.
    async fn get_nodes_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        node_keys: &[NodeKey],
    ) -> Result<graph_storage_sdk::models::NodeBatch, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_node_batch(&self.config, node_keys)?;
        let mut distinct = std::collections::BTreeSet::new();
        let asked: Vec<NodeKey> = node_keys
            .iter()
            .filter(|key| distinct.insert(key.as_str()))
            .cloned()
            .collect();
        let mut batch = graph_storage_sdk::models::NodeBatch::default();
        if asked.is_empty() {
            return Ok(batch);
        }
        let ctx = Self::store_ctx(&auth, None);
        let ids: BTreeMap<NodeKey, graph_storage_sdk::models::NodeId> = self
            .store
            .resolve_node_ids(&ctx, &asked)
            .await?
            .into_iter()
            .collect();

        let budget = self.config.response_max_bytes;
        let item_ceiling = u64::from(self.config.item_max_bytes).max(1);
        let mut spent: u64 = 0;
        let mut cursor = 0usize;
        while cursor < asked.len() {
            let take = budgeted_piece(budget.saturating_sub(spent), item_ceiling)
                .min(asked.len() - cursor);
            let piece = &asked[cursor..cursor + take];
            let piece_ids: Vec<_> = piece
                .iter()
                .filter_map(|key| ids.get(key).copied())
                .collect();
            let mut views: BTreeMap<NodeKey, NodeView> = if piece_ids.is_empty() {
                BTreeMap::new()
            } else {
                self.store
                    .hydrate_nodes(&ctx, &piece_ids)
                    .await?
                    .into_iter()
                    .map(|view| (view.node_key.clone(), view))
                    .collect()
            };
            for (offset, key) in piece.iter().enumerate() {
                let Some(view) = views.remove(key) else {
                    batch.missing.push(key.clone());
                    continue;
                };
                let cost = hydrated_bytes(&view);
                // The first node is answered whatever it costs: a row is at
                // most `item_max_bytes`, which the startup checks hold under
                // the budget, and a batch that answered nothing could never
                // make progress.
                if spent.saturating_add(cost) > budget && !batch.nodes.is_empty() {
                    batch.unread.extend(piece[offset..].iter().cloned());
                    batch.unread.extend(asked[cursor + take..].iter().cloned());
                    return Ok(batch);
                }
                spent = spent.saturating_add(cost);
                batch.nodes.push(view);
            }
            cursor += take;
        }
        Ok(batch)
    }

    /// The unmeasured body of [`Self::get_edge`], which carries its contract.
    async fn get_edge_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        edge_key: &EdgeKey,
    ) -> Result<EdgeView, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_identifier(&self.config, "edge_key", edge_key)?;
        Ok(self
            .store
            .get_edge(&Self::store_ctx(&auth, None), edge_key)
            .await?)
    }

    /// The unmeasured body of [`Self::list_node_edges`], which carries its contract.
    async fn list_node_edges_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        request: NodeEdgesRequest,
    ) -> Result<Page<EdgeView>, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_node_edges(&self.config, &request)?;
        let limit = request.limit.unwrap_or(self.config.edge_list_max_page);
        let direction = request.direction.unwrap_or(Direction::Either);
        let identity = admission::edge_listing_identity(
            &request.node_key,
            direction,
            &request.edge_type_patterns,
            &request.discriminators,
        );
        let position = request
            .cursor
            .as_deref()
            .map(|cursor| admission::edge_cursor_position(cursor, &identity))
            .transpose()?;
        let after = position.map(|(_, after)| after);
        let edge_types = self
            .resolve_patterns(&auth, &request.edge_type_patterns)
            .await?;
        let page = self
            .store
            .list_node_edges(
                &Self::store_ctx(&auth, None),
                &NodeEdgesQuery {
                    node_key: request.node_key,
                    direction,
                    edge_types,
                    discriminators: request.discriminators,
                    after,
                    limit,
                },
            )
            .await?;
        refuse_another_epoch(position, page.revision)?;
        let epoch = page.revision.source_epoch;
        Ok(Page {
            items: page.items,
            next_cursor: page
                .next_after
                .map(|after| admission::edge_cursor(epoch, after, &identity)),
            revision: page.revision,
        })
    }

    /// The unmeasured body of [`Self::list_edges_among`], which carries its contract.
    async fn list_edges_among_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        request: EdgesAmongRequest,
    ) -> Result<Page<EdgeRef>, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_edges_among(&self.config, &request)?;
        let identity = admission::edges_among_identity(
            &request.node_keys,
            &request.edge_type_patterns,
            &request.discriminators,
        );
        let position = request
            .cursor
            .as_deref()
            .map(|cursor| admission::edge_cursor_position(cursor, &identity))
            .transpose()?;
        let edge_types = self
            .resolve_patterns(&auth, &request.edge_type_patterns)
            .await?;
        let ctx = Self::store_ctx(&auth, None);
        let page = self
            .store
            .list_edges_among(
                &ctx,
                &EdgesAmongQuery {
                    node_keys: request.node_keys,
                    edge_types,
                    discriminators: request.discriminators,
                    after: position.map(|(_, after)| after),
                    limit: request.limit.unwrap_or(self.config.edges_among_max_page),
                },
            )
            .await?;
        refuse_another_epoch(position, page.revision)?;

        // The page is cut where the response budget ends and its cursor
        // continues from the last edge it carries, so a page of large
        // payloads is a short page rather than a refusal.
        let last = page.items.last().map(|(id, _)| *id);
        let (kept, over_bytes) = self
            .charge_listed_edges(&ctx, page.items, request.include_edge_payload)
            .await?;
        let next_after = if over_bytes {
            let Some((after, _)) = kept.last() else {
                return Err(DomainError::LimitExceeded {
                    what: format!(
                        "one edge exceeds response_max_bytes ({} bytes)",
                        self.config.response_max_bytes
                    ),
                });
            };
            Some(*after)
        } else if page.more {
            last
        } else {
            None
        };
        Ok(Page {
            items: kept.into_iter().map(|(_, edge)| edge).collect(),
            next_cursor: next_after
                .map(|after| admission::edge_cursor(page.revision.source_epoch, after, &identity)),
            revision: page.revision,
        })
    }

    /// The unmeasured body of [`Self::project_nodes`], which carries its contract.
    async fn project_nodes_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<NodeRow>, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_projection(&self.config, type_patterns, &query)?;
        let type_set = self.resolve_patterns(&auth, type_patterns).await?;
        let query = admission::bind_listing_to_cursor(query, type_set.as_ref())?;
        let page = self
            .store
            .project_table(
                &Self::store_ctx(&auth, None),
                ProjectionRequest { type_set, query },
            )
            .await?;

        // A page is refused rather than trimmed, which is the opposite of
        // what traversal does and for a reason the cursor forces. The
        // continuation token is minted by the platform pager for the rows the
        // *statement* returned; dropping rows behind it and handing the token
        // back would make the client resume past the rows it never saw --
        // silently losing them, which is worse than a refusal it can act on.
        // So the caller is told to ask for fewer.
        let spent: u64 = page.items.iter().map(row_bytes).sum();
        if spent > self.config.response_max_bytes {
            return Err(DomainError::LimitExceeded {
                what: format!(
                    "the page hydrates to {spent} bytes; response_max_bytes is {}. \
                     Ask for fewer rows with `$top`, or narrow `$select`",
                    self.config.response_max_bytes
                ),
            });
        }
        Ok(page)
    }

    /// The unmeasured body of [`Self::count_nodes`], which carries its contract.
    async fn count_nodes_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<NodeCount, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_count(&self.config, type_patterns, &query)?;
        let type_set = self.resolve_patterns(&auth, type_patterns).await?;
        Ok(self
            .store
            .count_table(
                &Self::store_ctx(&auth, None),
                ProjectionRequest { type_set, query },
                u64::from(self.config.projection_count_max),
            )
            .await?)
    }

    /// The unmeasured body of [`Self::search`], which carries its contract.
    async fn search_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        request: SearchRequest,
    ) -> Result<SearchResponse, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_search(&self.config, &request)?;
        let store_ctx = Self::store_ctx(&auth, None);

        // The query is embedded by the same provider ingest used
        // (`fr-vector-search`). No caller supplies a vector: one that came
        // from elsewhere could not be compared with anything stored.
        let arm = if matches!(request.mode, SearchMode::Vector | SearchMode::Hybrid) {
            let text = request.query.as_deref().unwrap_or_default();
            let query_vector = self
                .embedding
                .embed_query(text, store_ctx.budget, store_ctx.cancel.clone())
                .await?;
            self.embedding
                .active_epoch()
                .map(|epoch| graph_storage_sdk::plugin_api::VectorArm {
                    query_vector,
                    epoch,
                })
        } else {
            None
        };

        let mut answer = self.store.search(&store_ctx, request, arm).await?;
        // The same rule the traversal follows, in the same layer: counts are
        // not a memory bound, so the bytes are measured rather than inferred
        // from the arm limits. The startup check makes this unreachable under
        // a validated configuration, which is the point of having both -- one
        // is a promise about the deployment and the other is what happens if
        // the promise is wrong.
        let budget = self.config.response_max_bytes;
        let mut spent: u64 = 0;
        let before = answer.hits.len();
        answer.hits.retain(|hit| {
            spent = spent.saturating_add(hit_bytes(hit));
            spent <= budget
        });
        if answer.hits.len() < before {
            answer.truncated = Some(graph_storage_sdk::models::TruncationReason::ResponseBytes);
        }
        Ok(answer)
    }

    /// The unmeasured body of [`Self::revision`], which carries its contract.
    async fn revision_unobserved(
        &self,
        call: impl Into<Call<'_>>,
    ) -> Result<GraphRevision, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        Ok(self.store.revision(&Self::store_ctx(&auth, None)).await?)
    }

    // --- traversal -------------------------------------------------------------

    /// The unmeasured body of [`Self::traverse`], which carries its contract.
    async fn traverse_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        request: TraverseRequest,
    ) -> Result<TraversalResponse, DomainError> {
        self.traverse_returning(call, request, true).await
    }

    /// The unmeasured body of [`Self::traverse_edges`], which carries its contract.
    async fn traverse_edges_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        request: TraverseRequest,
    ) -> Result<EdgeTraversalResponse, DomainError> {
        let TraversalResponse {
            nodes: _,
            edges,
            seeds,
            truncated,
            revision,
            consistent_snapshot,
        } = self.traverse_returning(call, request, false).await?;
        Ok(EdgeTraversalResponse {
            edges,
            seeds,
            truncated,
            revision,
            consistent_snapshot,
        })
    }

    /// One traversal, with its nodes hydrated or left unread.
    async fn traverse_returning(
        &self,
        call: impl Into<Call<'_>>,
        request: TraverseRequest,
        hydrate: bool,
    ) -> Result<TraversalResponse, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_traverse(&self.config, &request)?;

        let plan = WalkPlan {
            depth: request.depth,
            max_nodes: request.max_nodes.unwrap_or(self.config.traversal_max_nodes),
            max_frontier: self.config.traversal_max_frontier,
            max_edges_scanned: self.config.traversal_max_edges_scanned,
            edge_types: self
                .resolve_patterns(&auth, &request.edge_type_patterns)
                .await?,
            direction: request.direction.unwrap_or(Direction::Either),
            discriminators: (!request.edge_discriminators.is_empty())
                .then(|| request.edge_discriminators.clone()),
            // A traversal's caller asked for a region and post-processes it,
            // so no node of the region is privileged over another.
            retention: Retention::Reached,
        };
        let node_types = self
            .resolve_patterns(&auth, &request.node_type_patterns)
            .await?;

        let output = WalkOutput {
            node_types,
            nodes: if hydrate {
                WalkNodes::All
            } else {
                WalkNodes::Unread
            },
            edge_payloads: request.include_edge_payload,
        };
        self.walk_and_hydrate(&auth, &request.seeds, plan, output)
            .await
    }

    /// The unmeasured body of [`Self::neighborhood`], which carries its contract.
    async fn neighborhood_unobserved(
        &self,
        call: impl Into<Call<'_>>,
        request: NeighborhoodRequest,
    ) -> Result<TraversalResponse, DomainError> {
        let auth = self
            .authorize(call, &authz::node_resource(), authz::actions::READ)
            .await?;
        admission::admit_neighborhood(&self.config, &request)?;

        let plan = WalkPlan {
            depth: request.depth,
            max_nodes: request
                .node_budget
                .unwrap_or(self.config.traversal_max_nodes),
            max_frontier: self.config.traversal_max_frontier,
            max_edges_scanned: self.config.traversal_max_edges_scanned,
            edge_types: None,
            direction: request.direction.unwrap_or(Direction::Either),
            discriminators: None,
            // A UI that can draw 200 of a hub's 5 000 neighbours wants the
            // structural core, not 200 arbitrary leaves
            // (`fr-neighborhood-projection`).
            retention: Retention::Degree,
        };
        let seeds = vec![request.root.clone()];
        let output = WalkOutput {
            node_types: None,
            nodes: if request.include_phantoms {
                WalkNodes::All
            } else {
                WalkNodes::WithoutPhantoms
            },
            edge_payloads: request.include_edge_payload,
        };
        self.walk_and_hydrate(&auth, &seeds, plan, output).await
    }

    /// Resolve GTS patterns to a registered-type set (never SQL text).
    async fn resolve_patterns(
        &self,
        auth: &Authorized,
        patterns: &[String],
    ) -> Result<Option<TypeIdSet>, DomainError> {
        if patterns.is_empty() {
            return Ok(None);
        }
        let set = self
            .store
            .resolve_type_set(&Self::store_ctx(auth, None), patterns)
            .await?;
        Ok(Some(set))
    }

    async fn walk_and_hydrate(
        &self,
        auth: &Authorized,
        seeds: &[NodeKey],
        plan: WalkPlan,
        output: WalkOutput,
    ) -> Result<TraversalResponse, DomainError> {
        // Two paths, chosen by what the store declares.
        //
        // A store that cannot hold a snapshot says so (`snapshots = false`;
        // the built-in `PostgreSQL` store is one). The walk then sees commits
        // that land between hops, and is bracketed by two revision reads so
        // the answer reports it: `consistent_snapshot` is false when a commit
        // landed during the walk, and the revision named is the one read
        // after it. This used to open a handle from such a store anyway and
        // stamp the answer with the handle's revision, so the declaration
        // protected nobody and the response named a state it never existed
        // at.
        //
        // A store that can hold one gets it across the whole compound read:
        // seed resolution, every hop and the final hydration observe one
        // graph state.
        let snapshot_ctx = Self::store_ctx(auth, None);
        if !self.store.capabilities().snapshots {
            let before = self.store.revision(&snapshot_ctx).await?;
            let mut result = self
                .walk_without_snapshot(auth, seeds, plan, output, before)
                .await?;
            let after = self.store.revision(&snapshot_ctx).await?;
            result.consistent_snapshot = before == after;
            result.revision = after;
            return Ok(result);
        }

        let snapshot = self.store.begin_read(&snapshot_ctx).await?;
        let result = self
            .walk_under_snapshot(auth, seeds, plan, output, &snapshot)
            .await;
        // Releasing the snapshot must never mask the walk's own outcome, so a
        // failure to close is logged rather than returned.
        if let Err(error) = self.store.end_read(snapshot).await {
            tracing::warn!(error = %logged(&error), "could not release the read snapshot");
        }
        result
    }

    /// The same walk with no snapshot handle, for a store that declines them.
    ///
    /// The store context carries `None` where a snapshot would go, which is
    /// what every arm already does with a store that ignores it -- the
    /// difference is that nothing now claims otherwise. `revision` is the one
    /// the caller read before the walk.
    async fn walk_without_snapshot(
        &self,
        auth: &Authorized,
        seeds: &[NodeKey],
        plan: WalkPlan,
        output: WalkOutput,
        revision: GraphRevision,
    ) -> Result<TraversalResponse, DomainError> {
        let standin = graph_storage_sdk::models::ReadSnapshot {
            id: uuid::Uuid::now_v7(),
            revision,
        };
        self.walk_under_snapshot(auth, seeds, plan, output, &standin)
            .await
    }

    async fn walk_under_snapshot(
        &self,
        auth: &Authorized,
        seeds: &[NodeKey],
        plan: WalkPlan,
        output: WalkOutput,
        snapshot: &graph_storage_sdk::models::ReadSnapshot,
    ) -> Result<TraversalResponse, DomainError> {
        let WalkOutput {
            node_types,
            nodes: returned,
            edge_payloads,
        } = output;
        let include_phantoms = !matches!(returned, WalkNodes::WithoutPhantoms);
        let ctx = Self::store_ctx(auth, Some(snapshot));

        let resolved = self.store.resolve_node_ids(&ctx, seeds).await?;
        // Deduped: the walk starts from a set, so the echo is that set and
        // not the request's spelling of it.
        let seed_keys: std::collections::BTreeSet<&str> =
            resolved.iter().map(|(key, _)| key.as_str()).collect();
        let admitted: Vec<NodeKey> = seed_keys.iter().map(|key| (*key).to_owned()).collect();
        let seed_ids: Vec<i64> = resolved.iter().map(|(_, id)| *id).collect();
        if seed_ids.is_empty() {
            // Denied and nonexistent seeds are indistinguishable; an empty
            // authorized seed set is an empty answer, not an error.
            return Ok(TraversalResponse {
                consistent_snapshot: true,
                nodes: Vec::new(),
                edges: Vec::new(),
                seeds: Vec::new(),
                truncated: None,
                revision: snapshot.revision,
            });
        }

        let seed_id_set: std::collections::BTreeSet<i64> = seed_ids.iter().copied().collect();
        let result = walk(self.engine.as_ref(), &ctx, seed_ids, &plan).await?;
        if matches!(returned, WalkNodes::Unread) {
            let edges = self
                .edges_of_walk(&ctx, &result, &seed_keys, node_types.as_ref())
                .await?;
            let answer = TraversalResponse {
                consistent_snapshot: true,
                nodes: Vec::new(),
                edges,
                seeds: admitted,
                truncated: result.truncated,
                revision: snapshot.revision,
            };
            return self.charge_edges_only(&ctx, answer, edge_payloads).await;
        }

        // `walk` returns the seeds first and then every other reached node in
        // the order retention prefers (`WalkResult`'s contract), and the byte
        // budget keeps a prefix of that order. So the rest is hydrated in the
        // same order, in pieces, and the first piece that crosses the budget
        // is the last one read: the nodes kept are exactly the ones a single
        // full hydration would have kept, without reading the ones it would
        // have thrown away.
        //
        // It used to hydrate the whole walk first -- up to
        // `traversal_max_nodes` full rows, payloads and all -- and measure
        // afterwards, so what the database sent and the process held was
        // bounded by the node count and not by `response_max_bytes`: a
        // thousand nodes of a quarter of a megabyte each is 256 MB read to
        // answer inside a 64 MiB budget.
        let seed_count = result
            .nodes
            .iter()
            .take_while(|id| seed_id_set.contains(id))
            .count();
        let (seed_part, rest) = result.nodes.split_at(seed_count);

        let budget = self.config.response_max_bytes;
        let item_ceiling = u64::from(self.config.item_max_bytes).max(1);
        let (mut nodes, mut spent) = self.hydrate_seeds(&ctx, seed_part).await?;
        // The seeds are in `spent` already and exempt from the cut; what
        // follows is only the rest. Each piece is as many rows as the
        // remaining budget is guaranteed to hold at `item_max_bytes` apiece,
        // so reading past the budget costs at most one row, not the walk.
        // Output filtering is applied per piece and before a row is charged:
        // everything past the seeds must pass the node-type filter and the
        // phantom toggle, and a row that does not is not part of the answer.
        let mut phantom = PhantomTypes::default();
        let filtered = self
            .passing_ids(
                &ctx,
                rest,
                node_types.as_ref(),
                include_phantoms,
                &mut phantom,
            )
            .await?;
        let rest = filtered.as_deref().unwrap_or(rest);
        let mut over_bytes = false;
        let mut cursor = 0usize;
        while cursor < rest.len() && !over_bytes {
            let take =
                budgeted_piece(budget.saturating_sub(spent), item_ceiling).min(rest.len() - cursor);
            let piece = &rest[cursor..cursor + take];
            cursor += take;

            let views = self.store.hydrate_nodes(&ctx, piece).await?;
            if !include_phantoms {
                phantom
                    .learn(self.store.as_ref(), &ctx, views.iter().map(|v| &v.type_id))
                    .await?;
            }
            for view in views {
                if let Some(set) = &node_types
                    && !set.contains(&view.type_id)
                {
                    continue;
                }
                if !include_phantoms && phantom.contains(&view.type_id) {
                    continue;
                }
                spent = spent.saturating_add(hydrated_bytes(&view));
                if spent > budget {
                    over_bytes = true;
                    break;
                }
                nodes.push(view);
            }
        }

        // An edge whose endpoint the filter removed goes with it. The
        // filter's whole purpose is that those nodes are not part of the
        // answer, and an edge naming one both dangles — a caller drawing the
        // result has a line to nothing — and says the node exists, which for
        // the phantom toggle is precisely what the caller asked not to be
        // told. Same rule as the edge read: an edge is a statement about two
        // nodes, and it is returned when both are visible.
        let surviving: std::collections::BTreeSet<&str> =
            nodes.iter().map(|view| view.node_key.as_str()).collect();
        let edges: Vec<_> = result
            .edges
            .iter()
            .filter(|edge| {
                surviving.contains(edge.src.as_str()) && surviving.contains(edge.dst.as_str())
            })
            .cloned()
            .collect();

        // Edges pay too. Measuring the nodes and appending the edges for free
        // is a budget on half the answer, and the half it leaves out is the
        // one that grows fastest: a dense neighbourhood has many more edges
        // than nodes, and each carries four caller-controlled strings.
        //
        // Cut after the nodes rather than before, because the asymmetry runs
        // that way: an edge without its endpoints is a line drawn to nothing,
        // while a node without some of its edges is simply a node with fewer
        // edges.
        let (edges, over_bytes) = self
            .charge_edges(&ctx, edges, edge_payloads, &mut spent, over_bytes)
            .await?;

        let truncated = if over_bytes {
            Some(graph_storage_sdk::models::TruncationReason::ResponseBytes)
        } else {
            result.truncated
        };

        Ok(TraversalResponse {
            // Overwritten by the caller when the store declines snapshots.
            consistent_snapshot: true,
            nodes,
            edges,
            seeds: admitted,
            truncated,
            revision: snapshot.revision,
        })
    }

    /// The walk's edges between the nodes a hydrated answer would return,
    /// found without hydrating any.
    ///
    /// A walk that ran to its depth with no type filter returns every node
    /// its edges name, so its edges are the answer as they are. A filter, or
    /// a budget that stopped the walk short of a node an edge had already
    /// named, asks the store for the reached nodes' keys and types.
    async fn edges_of_walk(
        &self,
        ctx: &StoreCtx<'_>,
        result: &WalkResult,
        seeds: &std::collections::BTreeSet<&str>,
        node_types: Option<&TypeIdSet>,
    ) -> Result<Vec<EdgeRef>, DomainError> {
        if node_types.is_none() && result.truncated.is_none() {
            return Ok(result.edges.clone());
        }
        let returned: std::collections::BTreeSet<NodeKey> = self
            .store
            .node_refs(ctx, &result.nodes)
            .await?
            .into_iter()
            .filter(|node| {
                seeds.contains(node.node_key.as_str())
                    || node_types.is_none_or(|set| set.contains(&node.type_id))
            })
            .map(|node| node.node_key)
            .collect();
        Ok(result
            .edges
            .iter()
            .filter(|edge| returned.contains(&edge.src) && returned.contains(&edge.dst))
            .cloned()
            .collect())
    }

    /// The listed edges that fit the response budget, with their payloads when
    /// asked, and whether one did not. Every edge stays with its storage id:
    /// under a scope of several tenants two of them may have one key.
    async fn charge_listed_edges(
        &self,
        ctx: &StoreCtx<'_>,
        edges: Vec<(i64, EdgeRef)>,
        payloads: bool,
    ) -> Result<(Vec<(i64, EdgeRef)>, bool), DomainError> {
        let budget = self.config.response_max_bytes;
        let item_ceiling = u64::from(self.config.item_max_bytes).max(1);
        let mut spent: u64 = 0;
        let mut kept = Vec::with_capacity(edges.len());
        let mut pending = std::collections::VecDeque::from(edges);
        while !pending.is_empty() {
            // In pieces the remaining budget is guaranteed to hold, as a
            // walk's payloads are read (`charge_edges`).
            let take = if payloads {
                budgeted_piece(budget.saturating_sub(spent), item_ceiling).min(pending.len())
            } else {
                pending.len()
            };
            let piece: Vec<_> = pending.drain(..take).collect();
            let mut found = if payloads {
                let ids: Vec<i64> = piece.iter().map(|(id, _)| *id).collect();
                self.store.listed_edge_payloads(ctx, &ids).await?
            } else {
                BTreeMap::new()
            };
            for (id, mut edge) in piece {
                if payloads {
                    let Some(payload) = found.remove(&id) else {
                        continue;
                    };
                    edge.payload = Some(payload);
                }
                spent = spent.saturating_add(edge_bytes(&edge));
                if spent > budget {
                    return Ok((kept, true));
                }
                kept.push((id, edge));
            }
        }
        Ok((kept, false))
    }

    /// Hydrate a walk's seeds, and say what they spent of the budget.
    ///
    /// Counts are not a memory bound. `traversal_max_nodes` elements of
    /// `item_max_bytes` each is gigabytes at the hard limits, and every
    /// individual number in that is legal -- so the arm whose count
    /// ceiling does not fit inside `response_max_bytes` measures instead.
    /// The projection page, the search arms and a node read do fit, which
    /// is checked once at startup rather than per request.
    ///
    /// **Seeds are exempt, exactly as they are from the output filter.**
    /// The response echoes the seeds it admitted, so a seed cut here
    /// leaves the answer naming a node that is not in it -- and the
    /// contract says seeds always survive truncation. When the seeds alone
    /// do not fit there is no honest truncation left to make, and the read
    /// is refused rather than answered with something that breaks its own
    /// promise.
    ///
    /// The seeds are read the way the rest is, in pieces the remaining
    /// budget is guaranteed to hold, and the refusal comes at the first
    /// row that crosses it. They used to be read in one call and measured
    /// afterwards, so a seed set of `traversal_max_nodes` large rows was
    /// read in full -- the very overshoot the pieces exist to stop
    /// -- only to be refused.
    async fn hydrate_seeds(
        &self,
        ctx: &StoreCtx<'_>,
        seed_part: &[graph_storage_sdk::models::NodeId],
    ) -> Result<(Vec<NodeView>, u64), DomainError> {
        let budget = self.config.response_max_bytes;
        let item_ceiling = u64::from(self.config.item_max_bytes).max(1);
        let mut nodes = Vec::with_capacity(seed_part.len());
        let mut spent: u64 = 0;
        let mut cursor = 0usize;
        while cursor < seed_part.len() {
            let take = budgeted_piece(budget.saturating_sub(spent), item_ceiling)
                .min(seed_part.len() - cursor);
            let piece = &seed_part[cursor..cursor + take];
            cursor += take;
            for view in self.store.hydrate_nodes(ctx, piece).await? {
                spent = spent.saturating_add(hydrated_bytes(&view));
                if spent > budget {
                    return Err(DomainError::LimitExceeded {
                        what: format!(
                            "the seeds alone exceed response_max_bytes ({budget} bytes): \
                             seed {} of {} crosses it. Ask for fewer seeds",
                            nodes.len() + 1,
                            seed_part.len()
                        ),
                    });
                }
                nodes.push(view);
            }
        }
        Ok((nodes, spent))
    }

    /// The reached nodes that pass the output filter, read by type alone;
    /// `None` when there is no filter or the store cannot say.
    ///
    /// A filtered read asks the store for the types first, when it can
    /// answer, and hydrates only the rows that pass. A row the filter
    /// drops after hydration is read and never charged, so near the
    /// budget -- where a piece is one row -- a walk made mostly of
    /// filtered nodes cost one round trip per node, up to
    /// `traversal_max_nodes` of them. The filter after hydration stays, for a
    /// store that cannot say and for a row that changed type in between.
    async fn passing_ids(
        &self,
        ctx: &StoreCtx<'_>,
        reached: &[graph_storage_sdk::models::NodeId],
        node_types: Option<&TypeIdSet>,
        include_phantoms: bool,
        phantom: &mut PhantomTypes,
    ) -> Result<Option<Vec<graph_storage_sdk::models::NodeId>>, DomainError> {
        if node_types.is_none() && include_phantoms {
            return Ok(None);
        }
        let typed = match self.store.node_types(ctx, reached).await {
            Ok(typed) => typed,
            Err(graph_storage_sdk::plugin_api::GraphStoreError::Unsupported { .. }) => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if !include_phantoms {
            phantom
                .learn(self.store.as_ref(), ctx, typed.iter().map(|(_, t)| t))
                .await?;
        }
        let keep: std::collections::BTreeSet<graph_storage_sdk::models::NodeId> = typed
            .into_iter()
            .filter(|(_, type_id)| {
                node_types.is_none_or(|set| set.contains(type_id))
                    && (include_phantoms || !phantom.contains(type_id))
            })
            .map(|(id, _)| id)
            .collect();
        Ok(Some(
            reached
                .iter()
                .copied()
                .filter(|id| keep.contains(id))
                .collect(),
        ))
    }

    /// Charge an answer without nodes to the response budget.
    async fn charge_edges_only(
        &self,
        ctx: &StoreCtx<'_>,
        mut answer: TraversalResponse,
        edge_payloads: bool,
    ) -> Result<TraversalResponse, DomainError> {
        let (edges, over_bytes) = self
            .charge_edges(ctx, answer.edges, edge_payloads, &mut 0, false)
            .await?;
        answer.edges = edges;
        if over_bytes {
            answer.truncated = Some(graph_storage_sdk::models::TruncationReason::ResponseBytes);
        }
        Ok(answer)
    }

    /// Charge the walk's edges to the response budget after its nodes, and
    /// carry their payloads when asked. Returns the edges kept and whether
    /// the budget was crossed (already crossed by the nodes, or here).
    async fn charge_edges(
        &self,
        ctx: &StoreCtx<'_>,
        mut edges: Vec<graph_storage_sdk::models::EdgeRef>,
        edge_payloads: bool,
        spent: &mut u64,
        mut over_bytes: bool,
    ) -> Result<(Vec<graph_storage_sdk::models::EdgeRef>, bool), DomainError> {
        let budget = self.config.response_max_bytes;
        let item_ceiling = u64::from(self.config.item_max_bytes).max(1);
        // Payloads, when asked for, are read the way node rows are: in
        // pieces the remaining budget is guaranteed to hold, so an answer
        // that runs out of bytes stops reading at the first piece that
        // crosses it rather than after every payload of the walk. An edge
        // whose payload the store no longer returns -- removed or hidden
        // between the hop that found it and this read -- is left out, as a
        // node that vanished before hydration is.
        if edge_payloads && !over_bytes {
            let mut kept = Vec::with_capacity(edges.len());
            let mut pending = std::collections::VecDeque::from(edges);
            'pieces: while !pending.is_empty() {
                let take =
                    budgeted_piece(budget.saturating_sub(*spent), item_ceiling).min(pending.len());
                let piece: Vec<_> = pending.drain(..take).collect();
                let keys: Vec<EdgeKey> = piece.iter().map(|edge| edge.edge_key.clone()).collect();
                let mut payloads = self.store.edge_payloads(ctx, &keys).await?;
                for mut edge in piece {
                    let Some(payload) = payloads.remove(&edge.edge_key) else {
                        continue;
                    };
                    edge.payload = Some(payload);
                    *spent = spent.saturating_add(edge_bytes(&edge));
                    if *spent > budget {
                        over_bytes = true;
                        break 'pieces;
                    }
                    kept.push(edge);
                }
            }
            edges = kept;
        } else {
            edges.retain(|edge| {
                if over_bytes {
                    return false;
                }
                *spent = spent.saturating_add(edge_bytes(edge));
                if *spent > budget {
                    over_bytes = true;
                    return false;
                }
                true
            });
        }

        Ok((edges, over_bytes))
    }
}

/// An edge listing's cursor carries the epoch it was minted on (DESIGN § Read
/// Consistency Contract): a position on an abandoned timeline names an id the
/// restored store may have given to another edge. The revision is not bound --
/// the built-in store cannot serve an older one, and a listing that failed on
/// every write would never finish under ingest -- so each page reports the
/// revision it observed instead.
fn refuse_another_epoch(
    position: Option<(i64, i64)>,
    observed: GraphRevision,
) -> Result<(), DomainError> {
    match position {
        Some((epoch, _)) if epoch != observed.source_epoch => Err(DomainError::StaleCursor {
            message: format!(
                "the cursor was minted on source epoch {epoch} and the store is on epoch {}; \
                 start the listing again without a cursor",
                observed.source_epoch
            ),
        }),
        _ => Ok(()),
    }
}

/// Which types a walk has learned to be phantom-family. Each type is asked
/// about once per walk, however many pieces its nodes hydrate in, and a walk
/// that keeps phantoms asks nothing.
#[derive(Default)]
struct PhantomTypes {
    asked: std::collections::BTreeSet<GtsTypeId>,
    phantom: std::collections::BTreeSet<GtsTypeId>,
}

impl PhantomTypes {
    /// Ask the store about the types not asked about yet. A failure fails the
    /// read: an answer that went on without it would carry the phantoms its
    /// caller excluded.
    async fn learn(
        &mut self,
        store: &dyn GraphStoreV1,
        ctx: &StoreCtx<'_>,
        type_ids: impl Iterator<Item = &GtsTypeId>,
    ) -> Result<(), DomainError> {
        let mut unknown = Vec::new();
        for type_id in type_ids {
            if self.asked.insert(type_id.clone()) {
                unknown.push(type_id.clone());
            }
        }
        if !unknown.is_empty() {
            self.phantom
                .extend(store.phantom_types(ctx, &unknown).await?);
        }
        Ok(())
    }

    fn contains(&self, type_id: &GtsTypeId) -> bool {
        self.phantom.contains(type_id)
    }
}

/// What a walk's answer keeps and carries, as opposed to how far it walks
/// (`WalkPlan`).
struct WalkOutput {
    /// Past the seeds, only nodes of these types; `None` keeps every type.
    node_types: Option<TypeIdSet>,
    nodes: WalkNodes,
    /// Read each returned edge's payload onto its reference.
    edge_payloads: bool,
}

/// Which of the reached nodes an answer reads and returns.
enum WalkNodes {
    All,
    WithoutPhantoms,
    /// None: the answer is the walk's edges.
    Unread,
}

/// The registered type, or `None` when there is none. A lookup that failed
/// for another reason is that failure, not an absent type.
async fn stored_type(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    type_id: &str,
) -> Result<Option<TypeRecord>, DomainError> {
    match store.get_type(ctx, &type_id.to_owned()).await {
        Ok(record) => Ok(Some(record)),
        Err(graph_storage_sdk::plugin_api::GraphStoreError::NotFound) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The stable reason and the message of a failure that is about the type
/// being registered. Every other failure is the call's own and comes back as
/// it was.
fn refusal(error: DomainError) -> Result<(&'static str, String), DomainError> {
    use crate::domain::error::reasons;
    Ok(match error {
        DomainError::CasConflict { reason } => (reasons::CAS_CONFLICT, reason),
        DomainError::InvalidArgument { message } => (reasons::INVALID_ARGUMENT, message),
        DomainError::InvalidQuery { message } => (reasons::SCHEMA_VIOLATION, message),
        DomainError::LimitExceeded { what } => (reasons::LIMIT_EXCEEDED, what),
        DomainError::Validation { items } => {
            let messages: Vec<String> = items.into_iter().map(|item| item.message).collect();
            (reasons::SCHEMA_VIOLATION, messages.join("; "))
        }
        other => return Err(other),
    })
}

/// The most rows one traversal hydration piece asks for, whatever the budget
/// would allow: it bounds the id list a single statement carries.
const HYDRATION_PIECE_MAX: usize = 256;

/// How many rows the remaining budget is guaranteed to hold at
/// `item_ceiling` bytes apiece, as one piece: whole rows only, since a
/// fraction of a row is a row that may not fit, and at least one, so a
/// nearly spent budget still finds out whether the next row fits.
fn budgeted_piece(remaining: u64, item_ceiling: u64) -> usize {
    let fits = usize::try_from(remaining.div_euclid(item_ceiling)).unwrap_or(usize::MAX);
    fits.clamp(1, HYDRATION_PIECE_MAX)
}

/// What one hydrated node costs to hold and to encode.
///
/// The payload dominates and the adjacency is the other half that grows: a
/// node carries its neighbours' keys and types too, and a traversal returns
/// many such nodes. Counting only the payload would make this a payload
/// budget rather than a response budget.
///
/// Every field is named, none behind `..`, here and in every `*_bytes`
/// function below: a string added to a response type is a compile error here until it
/// is counted, rather than bytes the budget silently never sees. The envelope
/// is the one thing left out -- its key repeats `node_key` and the rest is
/// gear-assigned and fixed in size.
fn hydrated_bytes(view: &graph_storage_sdk::models::NodeView) -> u64 {
    let graph_storage_sdk::models::NodeView {
        node_key,
        type_id,
        name,
        payload,
        has_embedding: _,
        labels,
        adjacency,
        adjacency_truncated: _,
        envelope: _,
    } = view;
    let payload = payload.as_ref().map_or(0, |value| {
        serde_json::to_vec(value).map_or(u64::MAX, |bytes| bytes.len() as u64)
    });
    let adjacency: u64 = adjacency.iter().map(adjacency_bytes).sum();
    let labels: u64 = labels.iter().map(|label| label.len() as u64).sum();
    payload
        .saturating_add(adjacency)
        .saturating_add(labels)
        .saturating_add(node_key.len() as u64)
        .saturating_add(type_id.len() as u64)
        .saturating_add(name.as_ref().map_or(0, |name| name.len() as u64))
}

/// What one adjacency entry costs: five caller-controlled strings.
fn adjacency_bytes(entry: &graph_storage_sdk::models::AdjacencyEntry) -> u64 {
    let graph_storage_sdk::models::AdjacencyEntry {
        edge_key,
        edge_type_id,
        side: _,
        neighbor_key,
        neighbor_type_id,
        discriminator,
    } = entry;
    (edge_key.len()
        + edge_type_id.len()
        + neighbor_key.len()
        + neighbor_type_id.len()
        + discriminator.as_ref().map_or(0, String::len)) as u64
}

/// What one search hit costs to carry.
///
/// A hit is a key, a type, a name and its per-arm ranks -- deliberately not a
/// payload, which is what the ranking projection exists to avoid reading. It
/// is still caller-controlled text, so it is still measured.
fn hit_bytes(hit: &graph_storage_sdk::models::SearchHit) -> u64 {
    let graph_storage_sdk::models::SearchHit {
        node_key,
        type_id,
        name,
        score: _,
        arms,
        snippet,
    } = hit;
    (node_key.len()
        + type_id.len()
        + name.as_ref().map_or(0, String::len)
        + snippet.as_ref().map_or(0, String::len)
        + arms.len() * std::mem::size_of::<graph_storage_sdk::models::ArmHit>()) as u64
}

/// What one projected row costs to carry.
fn row_bytes(row: &NodeRow) -> u64 {
    let NodeRow {
        node_key,
        type_id,
        name,
        payload,
        envelope: _,
    } = row;
    let payload = payload.as_ref().map_or(0, |value| {
        serde_json::to_vec(value).map_or(u64::MAX, |bytes| bytes.len() as u64)
    });
    payload
        .saturating_add(node_key.len() as u64)
        .saturating_add(type_id.len() as u64)
        .saturating_add(name.as_ref().map_or(0, |name| name.len() as u64))
}

/// What one traversed edge costs to carry: five caller-controlled strings,
/// and the payload when the request asked for it.
fn edge_bytes(edge: &graph_storage_sdk::models::EdgeRef) -> u64 {
    let graph_storage_sdk::models::EdgeRef {
        edge_key,
        edge_type_id,
        src,
        dst,
        discriminator,
        payload,
    } = edge;
    let payload = payload.as_ref().map_or(0, |value| {
        serde_json::to_vec(value).map_or(u64::MAX, |bytes| bytes.len() as u64)
    });
    payload.saturating_add(
        (edge_key.len()
            + edge_type_id.len()
            + src.len()
            + dst.len()
            + discriminator.as_ref().map_or(0, String::len)) as u64,
    )
}
