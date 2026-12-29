//! Test whether the real registry admits a gear's GTS publication.
//!
//! Use the SDK's `MockTypesRegistry` for consumer behavior such as discovery,
//! handling read failures and inspecting calls. It does not validate instances
//! against their types. Use [`TestRegistry`] for admission and ownership checks.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use sea_orm_migration::MigratorTrait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use toolkit::gts_publication::GtsManifest;
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::{ConnectOpts, connect_db, migration_runner::run_migrations_for_testing};
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    GtsId, GtsInstanceId, GtsTypeId, LifecycleStatus, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt, Publication, PublicationError, PublisherContext, ReadOptions,
    ReconcileOptions, ReconcileReport, ReconcileStop, Reconciliation,
};

use crate::config::TypesRegistryConfig;
use crate::domain::error::DomainError;
use crate::domain::local_client::LocalClient;
use crate::domain::ports::metrics::NoopMetrics;
use crate::domain::registry_service::RegistryService;
use crate::domain::seeding::{SeedSet, seed};
use crate::infra::{outbox, storage};

/// An isolated SQLite registry. Keep it alive while using its platform client.
/// Dropping the fixture stops the admission workers.
pub struct TestRegistry {
    client: Arc<dyn PlatformTypesRegistryApi>,
    _outbox: toolkit_db::outbox::OutboxHandle,
}

impl std::fmt::Debug for TestRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestRegistry").finish_non_exhaustive()
    }
}

impl TestRegistry {
    /// Start empty and publish only the requested platform base type IDs.
    /// Pass `&[]` for a completely empty registry. Inventory instances and
    /// configured entities are excluded. Use [`Self::publish`] to add them.
    ///
    /// # Errors
    /// Fails on database or worker setup errors, missing or ambiguous base types,
    /// or a refused base publication.
    pub async fn new(base_types: &[&str]) -> Result<Self> {
        Self::with_config(base_types, TypesRegistryConfig::default()).await
    }

    /// As [`Self::new`], under `config` rather than the defaults: for documents a
    /// deployment admits only by configuration, such as a `registration_policy`
    /// that opens a namespace to another vendor. `config.entities` is ignored.
    ///
    /// # Errors
    /// As [`Self::new`], and for an invalid `config`.
    pub async fn with_config(base_types: &[&str], config: TypesRegistryConfig) -> Result<Self> {
        let mut bases = Vec::with_capacity(base_types.len());
        for &id in base_types {
            let mut entries = inventory::iter::<toolkit_gts::InventoryTypeSchema>
                .into_iter()
                .filter(|entry| entry.type_id == id);
            let entry = entries
                .next()
                .with_context(|| format!("missing base type {id}"))?;
            ensure!(
                entries.next().is_none(),
                "multiple definitions of base type {id}"
            );
            let schema: Value = serde_json::from_str(&(entry.schema_fn)())?;
            ensure!(
                schema["$id"] == format!("gts://{id}"),
                "expected gts://{id}, received {}",
                schema["$id"]
            );
            bases.push(schema);
        }
        let seeds = SeedSet::collect(bases, &config.entity_id_fields)?;
        let budget = config.worker.operation_timeout;

        let dsn = format!(
            "sqlite:file:gts-{}?mode=memory&cache=shared",
            uuid::Uuid::new_v4()
        );
        let db = connect_db(
            &dsn,
            ConnectOpts {
                max_conns: Some(4),
                min_conns: Some(1),
                ..Default::default()
            },
        )
        .await?;
        let mut migrations = storage::Migrator::migrations();
        migrations.extend(toolkit_db::outbox::outbox_migrations_with_prefix(
            outbox::TABLE_PREFIX,
        )?);
        run_migrations_for_testing(&db, migrations).await?;

        let dispatch = Arc::new(outbox::OutboxDispatch::new());
        let service = Arc::new(RegistryService::new(
            db.clone(),
            Arc::new(storage::Repos),
            config.validate()?,
            config,
            dispatch.clone(),
            Arc::new(NoopMetrics),
        ));
        let handle = outbox::start(db, &service, &dispatch).await?;
        seed(&service, &seeds, budget, &CancellationToken::new()).await?;
        Ok(Self {
            client: Arc::new(LocalClient::new(service)),
            _outbox: handle,
        })
    }

    /// The local platform API for consumer-specific assertions.
    #[must_use]
    pub fn platform(&self) -> Arc<dyn PlatformTypesRegistryApi> {
        Arc::clone(&self.client)
    }

    /// Publish with the runtime's publisher identity, version and startup budget.
    /// For an intentionally missing dependency, use [`Self::reconcile_until_stalled`]
    /// so the test does not wait for another publisher until the deadline.
    ///
    /// # Errors
    /// Returns the input or publication error if the manifest cannot be admitted.
    pub async fn publish_manifest(&self, manifest: &GtsManifest) -> Result<Reconciliation> {
        Ok(Publication::from_manifest(
            self.client.as_ref(),
            manifest.publisher_name(),
            manifest.publisher_version(),
            manifest.documents(),
        )?
        .publish(&CancellationToken::new())
        .await?)
    }

    /// Publish hand-built documents under an explicit publisher identity.
    ///
    /// # Errors
    /// Preserves the typed publication error and its per-document report.
    pub async fn publish(
        &self,
        publisher: PublisherContext,
        documents: &[(GtsId, Value)],
    ) -> Result<Reconciliation, PublicationError> {
        Publication::new(self.client.as_ref(), publisher, documents)
            .publish(&CancellationToken::new())
            .await
    }

    /// Inspect an incomplete publication without waiting for missing dependencies.
    ///
    /// # Errors
    /// Fails unless reconciliation stops because dependencies are missing.
    pub async fn reconcile_until_stalled(&self, manifest: &GtsManifest) -> Result<ReconcileReport> {
        let mut options = ReconcileOptions::default();
        options.stop_when_stalled = true;
        let publisher = PublisherContext {
            name: manifest.publisher_name().to_owned(),
            version: manifest.publisher_version().parse()?,
        };
        let error = self
            .client
            .reconcile_entities_and_await(
                &PlatformSecurityContext::outbound_marker(),
                &publisher,
                manifest.documents(),
                &options,
                &CancellationToken::new(),
            )
            .await
            .err()
            .context("manifest unexpectedly admitted")?;
        let report = ReconcileReport::from_canonical(&error)
            .with_context(|| format!("missing reconciliation report: {error:?}"))?;
        ensure!(
            report.stop == ReconcileStop::Stalled,
            "expected stalled publication: {report:?}"
        );
        Ok(report)
    }

    /// Verify that every document in a published manifest is active.
    ///
    /// # Errors
    /// Identifies the first unreadable or inactive document.
    pub async fn verify_active(&self, manifest: &GtsManifest) -> Result<()> {
        for (id, _) in manifest.documents() {
            let status = self
                .status(id)
                .await
                .with_context(|| format!("reading {id}"))?;
            ensure!(status == LifecycleStatus::Active, "{id} is {status:?}");
        }
        Ok(())
    }

    /// Read the stored lifecycle status of a type or instance.
    ///
    /// # Errors
    /// Returns the registry's error, `NotFound` for an absent identifier.
    pub async fn status(&self, id: &GtsId) -> Result<LifecycleStatus, CanonicalError> {
        fn invalid(e: impl std::fmt::Display) -> CanonicalError {
            DomainError::invalid_gts_id(e.to_string()).into()
        }
        let ctx = PlatformSecurityContext::outbound_marker();
        let options = ReadOptions::default();
        if id.is_type() {
            let id = GtsTypeId::try_new(id.as_ref()).map_err(invalid)?;
            Ok(self
                .client
                .get_type_schema(&ctx, &id, options)
                .await?
                .lifecycle_status)
        } else {
            let id = GtsInstanceId::try_new(id.as_ref()).map_err(invalid)?;
            Ok(self
                .client
                .get_instance(&ctx, &id, options)
                .await?
                .lifecycle_status)
        }
    }
}

#[cfg(test)]
#[path = "testing_tests.rs"]
mod tests;
