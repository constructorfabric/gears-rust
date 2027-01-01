use serde::de::DeserializeOwned;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use toolkit_contract::runtime::config::InternalTokenProvider;
use uuid::Uuid;

// Import configuration types from the config gear
use crate::{
    config::{ConfigError, ConfigProvider, gear_config_or_default},
    gear_config_required,
};

/// Database manager type, available with the `db` feature.
#[cfg(feature = "db")]
pub(crate) type DbManager = toolkit_db::DbManager;
#[cfg(feature = "db")]
use toolkit_db::{Db, DbError, legacy::DBProvider};

#[derive(Clone)]
#[must_use]
pub struct GearCtx {
    gear_name: Arc<str>,
    instance_id: Uuid,
    config_provider: Arc<dyn ConfigProvider>,
    client_hub: Arc<crate::client_hub::ClientHub>,
    cancellation_token: CancellationToken,
    internal_token_provider: Option<InternalTokenProvider>,
    client_tls: Option<toolkit_contract::runtime::tls::ClientTlsContext>,
    /// This gear's admitted GTS manifest; see [`GearCtx::gts_publication_manifest`].
    gts_publication_manifest: Option<Arc<crate::gts_publication::GtsManifest>>,
    /// Every gear's admitted manifest; see [`GearCtx::admitted_plugin_instance_ids`].
    gts_admitted: GtsAdmittedManifests,
    #[cfg(feature = "db")]
    db: Option<Db>,
}

/// Builder for creating gear-scoped contexts with resolved database handles.
///
/// Use [`GearContextBuilder::with_db_manager`] (feature `db`) to attach a
/// `DbManager` so `for_gear` can resolve a per-gear `DbHandle`.
#[must_use]
pub struct GearContextBuilder {
    instance_id: Uuid,
    config_provider: Arc<dyn ConfigProvider>,
    client_hub: Arc<crate::client_hub::ClientHub>,
    root_token: CancellationToken,
    internal_token_provider: Option<InternalTokenProvider>,
    client_tls: Option<toolkit_contract::runtime::tls::ClientTlsContext>,
    /// Admitted manifests by gear, filled once the application group's
    /// publication is admitted and before any application `init`.
    gts_publication_manifests: GtsAdmittedManifests,
    #[cfg(feature = "db")]
    db_manager: Option<Arc<DbManager>>, // internal only, never exposed to gears
}

impl GearContextBuilder {
    pub fn new(
        instance_id: Uuid,
        config_provider: Arc<dyn ConfigProvider>,
        client_hub: Arc<crate::client_hub::ClientHub>,
        root_token: CancellationToken,
    ) -> Self {
        Self {
            instance_id,
            config_provider,
            client_hub,
            root_token,
            internal_token_provider: None,
            client_tls: None,
            gts_publication_manifests: GtsAdmittedManifests::default(),
            #[cfg(feature = "db")]
            db_manager: None,
        }
    }

    /// Set the process-wide platform-plane credential source applied to every
    /// built [`GearCtx`]. See [`GearCtx::internal_token_provider`].
    pub fn with_internal_token_provider(mut self, provider: Option<InternalTokenProvider>) -> Self {
        self.internal_token_provider = provider;
        self
    }

    /// Set the process's inter-process TLS settings (ADR-0013) applied to
    /// every built [`GearCtx`]. See [`GearCtx::client_tls`].
    pub fn with_client_tls(
        mut self,
        tls: Option<toolkit_contract::runtime::tls::ClientTlsContext>,
    ) -> Self {
        self.client_tls = tls;
        self
    }

    /// The process's inter-process TLS settings, if any. Used by the runtime
    /// proxy-wiring phase for directory-resolving clients.
    #[must_use]
    pub(crate) fn client_tls(&self) -> Option<&toolkit_contract::runtime::tls::ClientTlsContext> {
        self.client_tls.as_ref()
    }

    /// The store the runtime fills with each gear's admitted manifest; every
    /// context built afterwards reads its gear's manifest from it.
    #[must_use]
    pub(crate) fn gts_admitted_manifests(&self) -> GtsAdmittedManifests {
        self.gts_publication_manifests.clone()
    }

    /// Attach a `DbManager` used by [`for_gear`](Self::for_gear) to resolve
    /// per-gear database handles.
    #[cfg(feature = "db")]
    pub fn with_db_manager(mut self, db_manager: Arc<DbManager>) -> Self {
        self.db_manager = Some(db_manager);
        self
    }

    /// Returns the process-level instance ID.
    #[must_use]
    pub fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    /// The process-wide platform-plane credential source, if any. Used by the
    /// runtime proxy-wiring phase to thread the credential into
    /// directory-resolving (`#[toolkit::consumes]`) clients.
    #[must_use]
    pub(crate) fn internal_token_provider(&self) -> Option<&InternalTokenProvider> {
        self.internal_token_provider.as_ref()
    }

    /// Build the context of a gear's `pre_init`: like [`for_gear`](Self::for_gear),
    /// but with no database handle and no admitted GTS manifest, since the
    /// gear's group is neither migrated nor published yet.
    pub(crate) fn for_gear_before_migrations(&self, gear_name: &str) -> GearCtx {
        GearCtx::new(
            Arc::<str>::from(gear_name),
            self.instance_id,
            self.config_provider.clone(),
            self.client_hub.clone(),
            self.root_token.child_token(),
        )
        .with_internal_token_provider(self.internal_token_provider.clone())
        .with_client_tls(self.client_tls.clone())
    }

    /// Build a gear-scoped context, resolving the `DbHandle` for the given
    /// gear when the `db` feature is enabled.
    ///
    /// Kept `async` in both configurations so callers don't need cfg branches
    /// around `.await`; under `not(feature = "db")` the future is ready on
    /// first poll.
    ///
    /// # Errors
    /// Returns an error if database resolution fails.
    #[cfg_attr(not(feature = "db"), allow(clippy::unused_async))]
    pub async fn for_gear(&self, gear_name: &str) -> anyhow::Result<GearCtx> {
        let ctx = GearCtx::new(
            Arc::<str>::from(gear_name),
            self.instance_id,
            self.config_provider.clone(),
            self.client_hub.clone(),
            self.root_token.child_token(),
        )
        .with_internal_token_provider(self.internal_token_provider.clone())
        .with_client_tls(self.client_tls.clone())
        .with_gts_admitted(self.gts_publication_manifests.clone());
        let ctx = match self.gts_publication_manifests.get(gear_name) {
            Some(manifest) => ctx.with_gts_publication_manifest(manifest),
            None => ctx,
        };
        #[cfg(feature = "db")]
        let ctx = if let Some(mgr) = &self.db_manager
            && let Some(handle) = mgr.get(gear_name).await?
        {
            ctx.with_db(handle)
        } else {
            ctx
        };
        Ok(ctx)
    }
}

/// Each gear's admitted GTS manifest, by gear name. Written once by the
/// runtime when the application group's publication is admitted; the
/// manifests are never rebuilt from the configuration afterwards.
#[derive(Clone, Default)]
pub(crate) struct GtsAdmittedManifests(
    Arc<
        parking_lot::RwLock<
            std::collections::HashMap<String, Arc<crate::gts_publication::GtsManifest>>,
        >,
    >,
);

impl GtsAdmittedManifests {
    /// Record `manifest` as admitted for its publisher gear.
    pub(crate) fn insert(&self, manifest: Arc<crate::gts_publication::GtsManifest>) {
        self.0
            .write()
            .insert(manifest.publisher_name().to_owned(), manifest);
    }

    /// The admitted manifest of `gear`, if any.
    #[must_use]
    fn get(&self, gear: &str) -> Option<Arc<crate::gts_publication::GtsManifest>> {
        self.0.read().get(gear).cloned()
    }

    /// Ids of every instance of plugin spec `P` across all admitted manifests,
    /// sorted and deduplicated.
    ///
    /// Matching follows GTS rules ([`gts::GtsId::matches_pattern`] against
    /// `P`'s type id), like the registry's own listing: instances of types
    /// derived from `P`, and of compatible minor versions of it (`…v1.0~…`
    /// under `…v1~`), count as instances of `P`.
    #[must_use]
    fn instance_ids_of<P: gts::GtsSchema>(&self) -> Vec<gts::GtsInstanceId> {
        // `P::TYPE_ID` is a spec's static type id, generated by its schema
        // macro, so it always parses; matching nothing is the only answer for
        // a spec that does not.
        let Some(spec) = crate::plugins::spec_instances_pattern::<P>() else {
            tracing::error!(
                type_id = P::TYPE_ID,
                "plugin spec type id is not a valid pattern"
            );
            return Vec::new();
        };
        let mut ids: Vec<gts::GtsInstanceId> = self
            .0
            .read()
            .values()
            .flat_map(|manifest| manifest.documents().iter())
            .map(|(id, _)| id)
            .filter(|id| crate::plugins::is_instance_of(id, &spec))
            // `gts` offers no conversion from a parsed `GtsId`; an instance id
            // that matched above always converts.
            .filter_map(|id| gts::GtsInstanceId::try_new(id.as_ref()).ok())
            .collect();
        ids.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        ids.dedup();
        ids
    }
}

impl GearCtx {
    /// Create a new gear-scoped context with all required fields.
    ///
    /// Attach a database entrypoint with [`with_db`](Self::with_db) (feature `db`).
    pub fn new(
        gear_name: impl Into<Arc<str>>,
        instance_id: Uuid,
        config_provider: Arc<dyn ConfigProvider>,
        client_hub: Arc<crate::client_hub::ClientHub>,
        cancellation_token: CancellationToken,
    ) -> Self {
        let gear_name: Arc<str> = gear_name.into();
        let client_hub = if client_hub.owner() == Some(&*gear_name) {
            client_hub
        } else {
            client_hub.for_gear(Arc::clone(&gear_name))
        };
        Self {
            client_hub,
            gear_name,
            instance_id,
            config_provider,
            cancellation_token,
            internal_token_provider: None,
            client_tls: None,
            gts_publication_manifest: None,
            gts_admitted: GtsAdmittedManifests::default(),
            #[cfg(feature = "db")]
            db: None,
        }
    }

    /// Attach the process-wide platform-plane credential source.
    ///
    /// **Wiring-only** (`#[doc(hidden)]`): set by [`GearContextBuilder::for_gear`]
    /// from the bootstrap-selected `InternalCredential`, not part of the public
    /// gear-facing API. See [`GearCtx::internal_token_provider`] for why the
    /// credential is kept off the gear API.
    #[doc(hidden)]
    pub fn with_internal_token_provider(mut self, provider: Option<InternalTokenProvider>) -> Self {
        self.internal_token_provider = provider;
        self
    }

    /// The process-wide platform-plane credential source, if any.
    ///
    /// **Wiring-only.** This is `#[doc(hidden)]` and intended solely for the
    /// `#[toolkit::provides]`-generated wiring, which moves it onto a generated
    /// client's [`ClientConfig`](toolkit_contract::runtime::config::ClientConfig)
    /// so platform-plane methods attach `X-ToolKit-Internal-Token`. It is **not**
    /// part of the public gear-facing API: the two-plane design injects the
    /// platform credential *below* the contract layer, and gear/plugin code must
    /// not read it — `InternalTokenProvider::current()` yields the rotating
    /// process credential that grants access to every system service, so exposing
    /// it to arbitrary co-hosted (incl. third-party) gears would let them forge
    /// platform-plane requests (`cpt-cf-adr-two-plane-auth`).
    ///
    /// `None` (Profile 1 / in-process) means platform-plane calls attach no
    /// credential.
    #[doc(hidden)]
    #[must_use]
    pub fn internal_token_provider(&self) -> Option<InternalTokenProvider> {
        self.internal_token_provider.clone()
    }

    /// Attach the process's inter-process TLS settings.
    ///
    /// **Wiring-only** (`#[doc(hidden)]`): set by [`GearContextBuilder::for_gear`].
    #[doc(hidden)]
    pub fn with_client_tls(
        mut self,
        tls: Option<toolkit_contract::runtime::tls::ClientTlsContext>,
    ) -> Self {
        self.client_tls = tls;
        self
    }

    /// The process's inter-process TLS settings (ADR-0013): the mode, the
    /// named TLS bundles and the default client bundle.
    ///
    /// **Wiring-only** (`#[doc(hidden)]`): read by client wiring and by
    /// process-level clients of system gears (the edge reverse proxy, the
    /// `OpenAPI` spec fetcher). `None` outside a bootstrapped process.
    #[doc(hidden)]
    #[must_use]
    pub fn client_tls(&self) -> Option<toolkit_contract::runtime::tls::ClientTlsContext> {
        self.client_tls.clone()
    }

    /// Attach the runtime's store of every gear's admitted manifest.
    pub(crate) fn with_gts_admitted(mut self, admitted: GtsAdmittedManifests) -> Self {
        self.gts_admitted = admitted;
        self
    }

    /// Attach this gear's admitted GTS manifest: the runtime's, after the barrier.
    pub(crate) fn with_gts_publication_manifest(
        mut self,
        manifest: Arc<crate::gts_publication::GtsManifest>,
    ) -> Self {
        self.gts_publication_manifest = Some(manifest);
        self
    }

    /// Attach an admitted-manifest fixture in downstream gear tests.
    ///
    /// Requires the `test-support` feature, enabled through a dev-dependency.
    /// This bypasses publication; tests of admission must exercise the runtime
    /// or publish through `PreparedGtsPublication` before using this helper.
    #[cfg(feature = "test-support")]
    pub fn with_gts_publication_manifest_for_test(
        self,
        manifest: Arc<crate::gts_publication::GtsManifest>,
    ) -> Self {
        self.with_gts_publication_manifest(manifest)
    }

    /// The documents of this gear's `gts_publication(...)`, admitted before `init`.
    /// Plugins bind scoped clients to its instances. This is the published manifest,
    /// never rebuilt from configuration.
    ///
    /// # Errors
    /// No `gts_publication(...)` declaration, or no admitted manifest in this context
    /// (e.g. during `pre_init` or outside the runtime).
    pub fn gts_publication_manifest(
        &self,
    ) -> anyhow::Result<Arc<crate::gts_publication::GtsManifest>> {
        self.gts_publication_manifest.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "gear '{}' has no admitted GTS manifest: it declares no `gts_publication(...)`, or the \
                 runtime did not publish it",
                self.gear_name
            )
        })
    }

    /// Ids of every instance of plugin spec `P` that any gear of this process
    /// published through its `gts_publication(...)`, as admitted to the types
    /// registry, sorted.
    ///
    /// The runtime admits every application gear's manifest before any
    /// application `init`, and the set never changes afterwards: it is what
    /// this binary and its configuration declare, not what the registry lists
    /// now. A consumer that must not lose track of a plugin (a security
    /// control whose absence would be a grant) can therefore treat these
    /// instances as expected, and refuse to proceed when one of them is no
    /// longer listed or has no client, instead of trusting a mutable registry
    /// listing.
    ///
    /// Empty in a context the runtime did not build (no publication was
    /// admitted there) and in `pre_init`.
    #[must_use]
    pub fn admitted_plugin_instance_ids<P: gts::GtsSchema>(&self) -> Vec<gts::GtsInstanceId> {
        self.gts_admitted.instance_ids_of::<P>()
    }

    /// Attach the shared handle or either generation of provider with `DbError`.
    #[cfg(feature = "db")]
    pub fn with_db(mut self, db: impl Into<Db>) -> Self {
        self.db = Some(db.into());
        self
    }

    // ---- public read-only API for gears ----

    #[inline]
    #[must_use]
    pub fn gear_name(&self) -> &str {
        &self.gear_name
    }

    /// Returns the process-level instance ID.
    ///
    /// This is a unique identifier for this process instance, shared by all gears
    /// in the same process. It is generated once at bootstrap.
    #[inline]
    #[must_use]
    pub fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    #[inline]
    #[must_use]
    pub fn config_provider(&self) -> &dyn ConfigProvider {
        &*self.config_provider
    }

    /// Get this gear's view of the `ClientHub` for dependency resolution.
    ///
    /// Local registrations are shared by all gears; remote proxies wired by
    /// this gear's `#[toolkit::consumes]` are its own (see
    /// [`ClientHub::for_gear`](crate::client_hub::ClientHub::for_gear)).
    #[inline]
    #[must_use]
    pub fn client_hub(&self) -> Arc<crate::client_hub::ClientHub> {
        self.client_hub.clone()
    }

    #[inline]
    #[must_use]
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Get a gear-scoped DB entrypoint for secure database operations.
    ///
    /// Returns `None` if no database is configured for this gear.
    /// During migration this returns the legacy provider. For async closures use
    /// `toolkit_db::DBProvider::<MyError>::new(ctx.db_required()?)` at service setup.
    ///
    /// # Security
    ///
    /// The returned `DBProvider<toolkit_db::DbError>`:
    /// - Is cheap to clone (shares an internal `Db`)
    /// - Provides `conn()` for non-transactional access (fails inside tx via guard)
    /// - Provides `transaction(..)` for transactional operations
    ///
    /// # Example
    ///
    /// ```ignore
    /// let db = ctx.db().ok_or_else(|| anyhow!("no db"))?;
    /// let conn = db.conn()?;
    /// let user = svc.get_user(&conn, &scope, id).await?;
    /// ```
    #[must_use]
    #[cfg(feature = "db")]
    pub fn db(&self) -> Option<DBProvider<DbError>> {
        self.db.clone().map(DBProvider::new)
    }

    /// Get a database handle, returning an error if not configured.
    ///
    /// This is a convenience method that combines `db()` with an error for
    /// gears that require database access.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is not configured for this gear.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let db = ctx.db_required()?;
    /// let conn = db.conn()?;
    /// let user = svc.get_user(&conn, &scope, id).await?;
    /// ```
    #[cfg(feature = "db")]
    pub fn db_required(&self) -> anyhow::Result<DBProvider<DbError>> {
        self.db().ok_or_else(|| {
            anyhow::anyhow!("Database is not configured for gear '{}'", self.gear_name)
        })
    }

    /// Deserialize the gear's config section into `T`.
    ///
    /// This reads the `gears.<name>.config` object for the current gear and
    /// deserializes it into the requested type.
    ///
    /// # Errors
    /// Returns `ConfigError` if the gear config is missing or deserialization fails.
    pub fn config<T: DeserializeOwned>(&self) -> Result<T, ConfigError> {
        gear_config_required(self.config_provider.as_ref(), &self.gear_name)
    }

    /// Deserialize the gear's config section into T, or use defaults if missing.
    ///
    /// This method uses lenient configuration loading: if the gear is not present in config,
    /// has no config section, or the gear entry is not an object, it returns `T::default()`.
    /// This allows gears to exist without configuration sections in the main config file.
    ///
    /// It extracts the 'config' field from: `gears.<name> = { database: ..., config: ... }`
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// #[derive(serde::Deserialize, Default)]
    /// struct MyConfig {
    ///     api_key: String,
    ///     timeout_ms: u64,
    /// }
    ///
    /// let config: MyConfig = ctx.config_or_default()?;
    /// ```
    ///
    /// # Errors
    /// Returns `ConfigError` if deserialization fails.
    pub fn config_or_default<T: DeserializeOwned + Default>(&self) -> Result<T, ConfigError> {
        gear_config_or_default(self.config_provider.as_ref(), &self.gear_name)
    }

    /// Like [`config()`](Self::config), but additionally expands `${VAR}` placeholders
    /// in fields marked with `#[expand_vars]`.
    ///
    /// # Errors
    /// Returns `ConfigError` if the gear config is missing, deserialization fails,
    /// or environment variable expansion fails.
    pub fn config_expanded<T>(&self) -> Result<T, ConfigError>
    where
        T: DeserializeOwned + crate::var_expand::ExpandVars,
    {
        let mut cfg: T = self.config()?;
        cfg.expand_vars().map_err(|e| ConfigError::VarExpand {
            gear: self.gear_name.to_string(),
            cause: e,
        })?;
        Ok(cfg)
    }

    /// Like [`config_or_default()`](Self::config_or_default), but additionally expands `${VAR}`
    /// placeholders
    /// in fields marked with `#[expand_vars]` (requires `#[derive(ExpandVars)]` on the config
    /// struct).
    ///
    /// Gears that do not need environment variable expansion should use
    /// [`config_or_default()`](Self::config_or_default).
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// #[derive(serde::Deserialize, Default, ExpandVars)]
    /// struct MyConfig {
    ///     #[expand_vars]
    ///     api_key: String,
    ///     timeout_ms: u64,
    /// }
    ///
    /// let config: MyConfig = ctx.config_expanded_or_default()?;
    /// ```
    ///
    /// # Errors
    /// Returns `ConfigError` if deserialization fails or if environment variable expansion fails.
    pub fn config_expanded_or_default<T>(&self) -> Result<T, ConfigError>
    where
        T: DeserializeOwned + Default + crate::var_expand::ExpandVars,
    {
        let mut cfg: T = self.config_or_default()?;
        cfg.expand_vars().map_err(|e| ConfigError::VarExpand {
            gear: self.gear_name.to_string(),
            cause: e,
        })?;
        Ok(cfg)
    }

    /// Get the raw JSON value of the gear's config section.
    /// Returns the 'config' field from: gears.<name> = { database: ..., config: ... }
    #[must_use]
    pub fn raw_config(&self) -> &serde_json::Value {
        use std::sync::LazyLock;

        static EMPTY: LazyLock<serde_json::Value> =
            LazyLock::new(|| serde_json::Value::Object(serde_json::Map::new()));

        if let Some(gear_raw) = self.config_provider.get_gear_config(&self.gear_name) {
            // Try new structure first: gears.<name> = { database: ..., config: ... }
            if let Some(obj) = gear_raw.as_object()
                && let Some(config_section) = obj.get("config")
            {
                return config_section;
            }
        }
        &EMPTY
    }

    /// Create a derivative context with the same references but no DB handle.
    /// Useful for gears that don't require database access.
    pub fn without_db(&self) -> GearCtx {
        GearCtx {
            gear_name: self.gear_name.clone(),
            instance_id: self.instance_id,
            config_provider: self.config_provider.clone(),
            client_hub: self.client_hub.clone(),
            cancellation_token: self.cancellation_token.clone(),
            internal_token_provider: self.internal_token_provider.clone(),
            client_tls: self.client_tls.clone(),
            gts_publication_manifest: self.gts_publication_manifest.clone(),
            gts_admitted: self.gts_admitted.clone(),
            #[cfg(feature = "db")]
            db: None,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;
    use std::collections::HashMap;

    #[derive(Debug, PartialEq, Deserialize, Default)]
    struct TestConfig {
        #[serde(default)]
        api_key: String,
        #[serde(default)]
        timeout_ms: u64,
        #[serde(default)]
        enabled: bool,
    }

    struct MockConfigProvider {
        gears: HashMap<String, serde_json::Value>,
    }

    impl MockConfigProvider {
        fn new() -> Self {
            let mut gears = HashMap::new();

            // Valid gear config
            gears.insert(
                "test_gear".to_owned(),
                json!({
                    "database": {
                        "url": "postgres://localhost/test"
                    },
                    "config": {
                        "api_key": "secret123",
                        "timeout_ms": 5000,
                        "enabled": true
                    }
                }),
            );

            Self { gears }
        }
    }

    impl ConfigProvider for MockConfigProvider {
        fn get_gear_config(&self, gear_name: &str) -> Option<&serde_json::Value> {
            self.gears.get(gear_name)
        }
    }

    #[cfg(feature = "db")]
    #[tokio::test]
    async fn database_context_accepts_both_provider_apis() -> anyhow::Result<()> {
        use toolkit_db::{ConnectOpts, TxConfig, connect_db};

        let db = connect_db("sqlite::memory:", ConnectOpts::default()).await?;
        let ctx = make_ctx("test_gear", json!({}));
        assert!(ctx.db_required().is_err());
        let ctx = ctx.with_db(DBProvider::new(db));
        let old = ctx.db_required()?;
        let new = toolkit_db::DBProvider::<DbError>::new(ctx.db_required()?);
        new.transaction(TxConfig::read_only(), async |_| {
            assert!(matches!(old.conn(), Err(DbError::ConnRequestedInsideTx)));
            Ok(())
        })
        .await?;
        let ctx = ctx.with_db(new);
        let raw: Db = ctx.db_required()?.into();
        ctx.db_required()?
            .transaction(|_| Box::pin(async { Ok(()) }))
            .await?;
        raw.transaction(TxConfig::read_write(), async |_| Ok::<_, DbError>(()))
            .await?;
        Ok(())
    }

    #[test]
    fn test_gear_ctx_config_with_valid_config() {
        let provider = Arc::new(MockConfigProvider::new());
        let ctx = GearCtx::new(
            "test_gear",
            Uuid::new_v4(),
            provider,
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        );

        let result: Result<TestConfig, ConfigError> = ctx.config();
        assert!(result.is_ok());

        let config = result.unwrap();
        assert_eq!(config.api_key, "secret123");
        assert_eq!(config.timeout_ms, 5000);
        assert!(config.enabled);
    }

    #[test]
    fn test_gear_ctx_config_returns_error_for_missing_gear() {
        let provider = Arc::new(MockConfigProvider::new());
        let ctx = GearCtx::new(
            "nonexistent_gear",
            Uuid::new_v4(),
            provider,
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        );

        let result: Result<TestConfig, ConfigError> = ctx.config();
        assert!(matches!(
            result,
            Err(ConfigError::GearNotFound { ref gear }) if gear == "nonexistent_gear"
        ));
    }

    #[test]
    fn test_gear_ctx_config_or_default_returns_default_for_missing_gear() {
        let provider = Arc::new(MockConfigProvider::new());
        let ctx = GearCtx::new(
            "nonexistent_gear",
            Uuid::new_v4(),
            provider,
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        );

        let result: Result<TestConfig, ConfigError> = ctx.config_or_default();
        assert!(result.is_ok());

        let config = result.unwrap();
        assert_eq!(config, TestConfig::default());
    }

    /// The `pre_init` context carries neither the database handle nor the
    /// admitted GTS manifest that the later contexts of the same gear carry.
    #[tokio::test]
    async fn the_context_before_migrations_has_no_database_and_no_admitted_manifest() {
        let builder = GearContextBuilder::new(
            Uuid::new_v4(),
            Arc::new(MockConfigProvider::new()),
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        );
        #[cfg(feature = "db")]
        let (builder, _dir) = {
            let dir = tempfile::TempDir::new().unwrap();
            let dsn = format!("sqlite://{}", dir.path().join("gear.db").display());
            let figment = figment::Figment::new().merge(figment::providers::Serialized::defaults(
                json!({ "gears": { "test_gear": { "database": { "dsn": dsn } } } }),
            ));
            let manager = DbManager::from_figment(figment, dir.path().to_path_buf()).unwrap();
            (builder.with_db_manager(Arc::new(manager)), dir)
        };
        builder.gts_admitted_manifests().insert(Arc::new(
            crate::gts_publication::GtsManifest::build("test_gear", "1.0.0", Vec::new()).unwrap(),
        ));

        let later = builder.for_gear("test_gear").await.unwrap();
        assert!(later.gts_publication_manifest().is_ok());
        #[cfg(feature = "db")]
        assert!(later.db().is_some());

        let early = builder.for_gear_before_migrations("test_gear");
        assert!(early.gts_publication_manifest().is_err());
        #[cfg(feature = "db")]
        assert!(early.db().is_none());
        assert_eq!(early.gear_name(), "test_gear");
    }

    /// Every gear's context sees the instances of a plugin spec that any gear
    /// published, and only that spec's; `pre_init` sees none.
    #[tokio::test]
    async fn admitted_plugin_instance_ids_span_every_gear_and_only_the_spec() {
        use crate::gts::PluginV1;
        use crate::gts_publication::{DeclarationSource, GtsManifest};
        use toolkit_gts::gts_type_schema;

        #[derive(Default)]
        #[gts_type_schema(
            dir_path = "schemas",
            base = PluginV1,
            type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.ctx_test.plugin.v1~"),
            description = "Context test plugin specification",
            properties = "",
        )]
        struct CtxTestSpecV1;

        #[derive(Default)]
        #[gts_type_schema(
            dir_path = "schemas",
            base = PluginV1,
            type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.ctx_other.plugin.v1~"),
            description = "Another context test plugin specification",
            properties = "",
        )]
        struct CtxOtherSpecV1;

        /// An instance's `(id, document text)`.
        fn pair((id, content): (impl ToString, serde_json::Value)) -> (String, String) {
            (id.to_string(), content.to_string())
        }

        let builder = GearContextBuilder::new(
            Uuid::new_v4(),
            Arc::new(MockConfigProvider::new()),
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        );
        let in_a = pair(
            PluginV1::<CtxTestSpecV1>::build_registration("vendor.x.b.plugin.v1", "vendor", 0)
                .unwrap(),
        );
        let other = pair(
            PluginV1::<CtxOtherSpecV1>::build_registration("vendor.x.o.plugin.v1", "vendor", 0)
                .unwrap(),
        );
        let in_b = pair(
            PluginV1::<CtxTestSpecV1>::build_registration("vendor.x.a.plugin.v1", "vendor", 0)
                .unwrap(),
        );
        builder.gts_admitted_manifests().insert(Arc::new(
            GtsManifest::build(
                "gear_a",
                "1.0.0",
                [DeclarationSource::new("a", vec![in_a.clone(), other])],
            )
            .unwrap(),
        ));
        // An instance under a compatible minor version of the spec is still an
        // instance of it, as the registry's GTS matching treats it.
        let minor_id = toolkit_gts::gts_id!(
            "cf.toolkit.plugins.plugin.v1~cf.core.ctx_test.plugin.v1.0~vendor.x.m.plugin.v1"
        );
        let mut minor_doc: serde_json::Value = serde_json::from_str(&in_b.1).unwrap();
        minor_doc["id"] = serde_json::Value::String(minor_id.to_owned());
        let in_minor = (minor_id.to_owned(), minor_doc.to_string());
        builder.gts_admitted_manifests().insert(Arc::new(
            GtsManifest::build(
                "gear_b",
                "1.0.0",
                [DeclarationSource::new(
                    "b",
                    vec![in_b.clone(), in_minor.clone()],
                )],
            )
            .unwrap(),
        ));

        // A gear that published nothing itself still sees every gear's instances.
        let ctx = builder.for_gear("gear_c").await.unwrap();
        let mut expected = vec![in_a.0, in_b.0, in_minor.0];
        expected.sort();
        let as_strings = |ids: Vec<gts::GtsInstanceId>| -> Vec<String> {
            ids.into_iter()
                .map(gts::GtsInstanceId::into_string)
                .collect()
        };
        assert_eq!(
            as_strings(ctx.admitted_plugin_instance_ids::<CtxTestSpecV1>()),
            expected
        );
        assert_eq!(
            as_strings(
                ctx.without_db()
                    .admitted_plugin_instance_ids::<CtxTestSpecV1>()
            ),
            expected
        );

        let early = builder.for_gear_before_migrations("gear_c");
        assert!(
            early
                .admitted_plugin_instance_ids::<CtxTestSpecV1>()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn internal_token_provider_flows_from_builder_to_ctx() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // The builder's provider must be threaded onto every `GearCtx` it
        // builds, and `GearCtx::internal_token_provider()` must return the SAME
        // provider (proven by observing the closure fire on `.current()`).
        let invoked = Arc::new(AtomicBool::new(false));
        let invoked_in_closure = Arc::clone(&invoked);
        let provider = InternalTokenProvider::new(move || {
            invoked_in_closure.store(true, Ordering::SeqCst);
            toolkit_contract::runtime::config::CredentialState::NotConfigured
        });

        let builder = GearContextBuilder::new(
            Uuid::new_v4(),
            Arc::new(MockConfigProvider::new()),
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        )
        .with_internal_token_provider(Some(provider));

        let ctx = builder.for_gear("test_gear").await.unwrap();
        let threaded = ctx.internal_token_provider();
        assert!(threaded.is_some(), "provider must be threaded onto GearCtx");

        // Invoking it runs the original closure — confirming identity, not a
        // freshly-defaulted provider. The configured closure yields no token.
        assert!(matches!(
            threaded.unwrap().current(),
            toolkit_contract::runtime::config::CredentialState::NotConfigured
        ));
        assert!(
            invoked.load(Ordering::SeqCst),
            "the threaded provider must be the one configured on the builder"
        );

        // A builder without a provider yields a context with none (Profile 1).
        let bare = GearContextBuilder::new(
            Uuid::new_v4(),
            Arc::new(MockConfigProvider::new()),
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        )
        .for_gear("test_gear")
        .await
        .unwrap();
        assert!(bare.internal_token_provider().is_none());
    }

    #[test]
    fn test_gear_ctx_instance_id() {
        let provider = Arc::new(MockConfigProvider::new());
        let instance_id = Uuid::new_v4();
        let ctx = GearCtx::new(
            "test_gear",
            instance_id,
            provider,
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        );

        assert_eq!(ctx.instance_id(), instance_id);
    }

    /// Issue #5686: a gear's context reads its own consumer proxy, not another
    /// gear's. Built the way the runtime builds it, through the builder.
    #[tokio::test]
    async fn a_gear_ctx_reads_its_own_proxy() {
        trait PingApi: Send + Sync {}
        struct Ping;
        impl PingApi for Ping {}

        let hub = Arc::new(crate::client_hub::ClientHub::default());
        let builder = GearContextBuilder::new(
            Uuid::new_v4(),
            Arc::new(MockConfigProvider::new()),
            Arc::clone(&hub),
            CancellationToken::new(),
        );
        let proxy: Arc<dyn PingApi> = Arc::new(Ping);
        hub.for_gear("a")
            .register_remote_proxy::<dyn PingApi>(Arc::clone(&proxy));

        let a = builder.for_gear("a").await.unwrap();
        let b = builder.for_gear("b").await.unwrap();

        assert_eq!(a.client_hub().owner(), Some("a"));
        assert!(Arc::ptr_eq(
            &a.client_hub().get::<dyn PingApi>().unwrap(),
            &proxy
        ));
        assert!(b.client_hub().try_get::<dyn PingApi>().is_none());
    }

    // --- config_expanded tests ---

    #[derive(Debug, PartialEq, Deserialize, Default, toolkit_macros::ExpandVars)]
    struct ExpandableConfig {
        #[expand_vars]
        #[serde(default)]
        api_key: String,
        #[expand_vars]
        #[serde(default)]
        endpoint: Option<String>,
        #[serde(default)]
        retries: u32,
    }

    fn make_ctx(gear_name: &str, config_json: serde_json::Value) -> GearCtx {
        let mut gears = HashMap::new();
        gears.insert(gear_name.to_owned(), config_json);
        let provider = Arc::new(MockConfigProvider { gears });
        GearCtx::new(
            gear_name,
            Uuid::new_v4(),
            provider,
            Arc::new(crate::client_hub::ClientHub::default()),
            CancellationToken::new(),
        )
    }

    #[test]
    fn config_expanded_resolves_env_vars() {
        let ctx = make_ctx(
            "expand_mod",
            json!({
                "config": {
                    "api_key": "${TOOLKIT_TEST_KEY}",
                    "endpoint": "https://${TOOLKIT_TEST_HOST}/api",
                    "retries": 3
                }
            }),
        );

        temp_env::with_vars(
            [
                ("TOOLKIT_TEST_KEY", Some("secret-42")),
                ("TOOLKIT_TEST_HOST", Some("example.com")),
            ],
            || {
                let cfg: ExpandableConfig = ctx.config_expanded().unwrap();
                assert_eq!(cfg.api_key, "secret-42");
                assert_eq!(cfg.endpoint.as_deref(), Some("https://example.com/api"));
                assert_eq!(cfg.retries, 3);
            },
        );
    }

    #[test]
    fn config_expanded_returns_error_on_missing_var() {
        let ctx = make_ctx(
            "expand_mod",
            json!({
                "config": {
                    "api_key": "${TOOLKIT_TEST_MISSING_VAR_XYZ}"
                }
            }),
        );

        temp_env::with_vars([("TOOLKIT_TEST_MISSING_VAR_XYZ", None::<&str>)], || {
            let err = ctx.config_expanded::<ExpandableConfig>().unwrap_err();
            assert!(
                matches!(err, ConfigError::VarExpand { ref gear, .. } if gear == "expand_mod"),
                "expected EnvExpand error, got: {err:?}"
            );
        });
    }

    #[test]
    fn config_expanded_skips_none_option_fields() {
        let ctx = make_ctx(
            "expand_mod",
            json!({
                "config": {
                    "api_key": "literal-key",
                    "retries": 5
                }
            }),
        );

        let cfg: ExpandableConfig = ctx.config_expanded().unwrap();
        assert_eq!(cfg.api_key, "literal-key");
        assert_eq!(cfg.endpoint, None);
        assert_eq!(cfg.retries, 5);
    }

    #[test]
    fn config_expanded_returns_error_when_missing() {
        let ctx = make_ctx("missing_mod", json!({}));
        let err = ctx.config_expanded::<ExpandableConfig>().unwrap_err();
        assert!(matches!(
            err,
            ConfigError::MissingConfigSection { ref gear } if gear == "missing_mod"
        ));
    }

    #[test]
    fn config_expanded_or_default_falls_back_to_default_when_missing() {
        let ctx = make_ctx("missing_mod", json!({}));
        let cfg: ExpandableConfig = ctx.config_expanded_or_default().unwrap();
        assert_eq!(cfg, ExpandableConfig::default());
    }

    // --- nested struct expansion ---

    #[derive(Debug, PartialEq, Deserialize, Default, toolkit_macros::ExpandVars)]
    struct NestedProvider {
        #[expand_vars]
        #[serde(default)]
        host: String,
        #[expand_vars]
        #[serde(default)]
        token: Option<String>,
        #[expand_vars]
        #[serde(default)]
        auth_config: Option<HashMap<String, String>>,
        #[serde(default)]
        port: u16,
    }

    #[derive(Debug, PartialEq, Deserialize, Default, toolkit_macros::ExpandVars)]
    struct NestedConfig {
        #[expand_vars]
        #[serde(default)]
        name: String,
        #[expand_vars]
        #[serde(default)]
        providers: HashMap<String, NestedProvider>,
        #[expand_vars]
        #[serde(default)]
        tags: Vec<String>,
    }

    #[test]
    fn config_expanded_resolves_nested_structs() {
        let ctx = make_ctx(
            "nested_mod",
            json!({
                "config": {
                    "name": "${TOOLKIT_NESTED_NAME}",
                    "providers": {
                        "primary": {
                            "host": "${TOOLKIT_NESTED_HOST}",
                            "token": "${TOOLKIT_NESTED_TOKEN}",
                            "auth_config": {
                                "header": "X-Api-Key",
                                "secret_ref": "${TOOLKIT_NESTED_SECRET}"
                            },
                            "port": 443
                        }
                    },
                    "tags": ["${TOOLKIT_NESTED_TAG}", "literal"]
                }
            }),
        );

        temp_env::with_vars(
            [
                ("TOOLKIT_NESTED_NAME", Some("my-service")),
                ("TOOLKIT_NESTED_HOST", Some("api.example.com")),
                ("TOOLKIT_NESTED_TOKEN", Some("sk-secret")),
                ("TOOLKIT_NESTED_SECRET", Some("key-12345")),
                ("TOOLKIT_NESTED_TAG", Some("production")),
            ],
            || {
                let cfg: NestedConfig = ctx.config_expanded().unwrap();
                assert_eq!(cfg.name, "my-service");
                assert_eq!(cfg.tags, vec!["production", "literal"]);

                let primary = cfg.providers.get("primary").expect("primary provider");
                assert_eq!(primary.host, "api.example.com");
                assert_eq!(primary.token.as_deref(), Some("sk-secret"));
                assert_eq!(primary.port, 443);

                let auth = primary.auth_config.as_ref().expect("auth_config present");
                assert_eq!(auth.get("header").map(String::as_str), Some("X-Api-Key"));
                assert_eq!(
                    auth.get("secret_ref").map(String::as_str),
                    Some("key-12345")
                );
            },
        );
    }

    #[test]
    fn config_expanded_nested_missing_var_returns_error() {
        let ctx = make_ctx(
            "nested_mod",
            json!({
                "config": {
                    "name": "ok",
                    "providers": {
                        "bad": { "host": "${TOOLKIT_NESTED_GONE}", "port": 80 }
                    }
                }
            }),
        );

        temp_env::with_vars([("TOOLKIT_NESTED_GONE", None::<&str>)], || {
            let err = ctx.config_expanded::<NestedConfig>().unwrap_err();
            assert!(
                matches!(err, ConfigError::VarExpand { ref gear, .. } if gear == "nested_mod"),
                "expected EnvExpand, got: {err:?}"
            );
        });
    }
}
