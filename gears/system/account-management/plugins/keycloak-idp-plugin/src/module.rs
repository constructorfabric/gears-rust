//! `toolkit` module wiring for the Keycloak `IdP` Plugin.

use std::sync::Arc;

use account_management_sdk::idp::IdpPluginClient;
use account_management_sdk::{
    IdpPluginSpecV1, PrincipalLifecycleHookSpecV1, PrincipalLifecycleHookV1,
};
use async_trait::async_trait;
use credstore_sdk::SecretRef;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use toolkit::{Gear, context::GearCtx};
use types_registry_sdk::GtsId;

use crate::config::{
    KeycloakIdpPluginConfig, KeycloakIdpPluginEnabledProbe, KeycloakIdpPluginInstanceProbe,
    realm_create_timeout_crowds_budget,
};
use crate::domain::credstore::{CredStoreReader, CredStoreWriter};
use crate::domain::kc::factory::KeycloakAdminClientFactory;
use crate::domain::metadata_codec::MetadataCodec;
use crate::domain::ports::metrics::{
    CredstoreMetricsPort, FailureMetricsPort, KcAdminMetricsPort, MetadataCodecMetricsPort,
    SaOpMetricsPort, TenantLifecycleMetricsPort, UserOpMetricsPort,
};
use crate::domain::ports::purge::TenantAccountPurgeHook;
use crate::domain::service_account_facade::ServiceAccountFacade;
use crate::domain::system_actor::build_system_ctx;
use crate::domain::tenant_facade::TenantFacade;
use crate::domain::user_facade::UserFacade;
use crate::idp_impl::KeycloakIdpPlugin;
use crate::infra::kc_http::ReqwestKcTransport;
use crate::infra::metrics::build_default_adapter;
use crate::lifecycle_hook::KeycloakLifecycleHook;

/// The GTS segment of this plugin's instance.
const INSTANCE_SEGMENT: &str = "cf.builtin.keycloak_idp.plugin.v1";

/// The GTS segment of the plugin's principal-lifecycle hook instance.
const HOOK_INSTANCE_SEGMENT: &str = "cf.builtin.keycloak_idp.lifecycle_hook.v1";

/// Keycloak `IdP` plugin. Set AM's `idp.vendor` to `"keycloak"` to select it.
/// No runtime dependency on account-management: the host may omit AM.
///
/// The runtime publishes the `PluginV1<IdpPluginSpecV1>` instance built from
/// the configuration (`entities`), to a local or remote registry, before any
/// application `init`. `init` builds the transport (reading the optional TLS
/// CA bundle from `CredStore`), pre-warms the bootstrap admin token — failing
/// fast as before — and binds the scoped `IdpPluginClient` to the admitted
/// instance. It also publishes and binds a principal-lifecycle hook, through
/// which AM tells the plugin that a tenant's name was erased.
#[toolkit::gear(
    name = "keycloak-idp-plugin",
    deps = [credstore],
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct KeycloakIdpPluginGear;

impl KeycloakIdpPluginGear {
    /// The publication's config-only documents: the plugin instance and the
    /// principal-lifecycle hook instance, unless the plugin is disabled.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let probe: KeycloakIdpPluginInstanceProbe = inputs.config_or_default()?;
        if !probe.enabled {
            return Ok(Vec::new());
        }
        // `vendor` and `priority` are what AM's `choose_plugin_instance`
        // matches against `account-management.idp.vendor`. The segment
        // distinguishes this plugin from `static-idp-plugin`
        // (`cf.builtin.static_idp.plugin.v1`); both sit in `cf.builtin`, and the
        // vendor knob, not the namespace, selects between them.
        let (id, document) = PluginV1::<IdpPluginSpecV1>::build_registration(
            INSTANCE_SEGMENT,
            probe.vendor.as_str(),
            probe.priority,
        )
        .map_err(|e| anyhow::anyhow!("keycloak-idp-plugin: build_registration: {e}"))?;
        // AM delivers every event to every hook instance; `vendor` and
        // `priority` are recorded but play no part.
        let (hook_id, hook_document) =
            PluginV1::<PrincipalLifecycleHookSpecV1>::build_registration(
                HOOK_INSTANCE_SEGMENT,
                probe.vendor,
                0,
            )
            .map_err(|e| anyhow::anyhow!("keycloak-idp-plugin: build_registration (hook): {e}"))?;
        Ok(vec![
            (GtsId::try_new(id.as_ref())?, document),
            (GtsId::try_new(hook_id.as_ref())?, hook_document),
        ])
    }
}

#[async_trait]
impl Gear for KeycloakIdpPluginGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        // Phase 1: read the `enabled` flag without requiring Keycloak fields.
        // Uses `config_or_default`: a missing `config` section takes the derived
        // `Default` (disabled), a present one enables the plugin unless it sets
        // `enabled: false`. The publication probe reads `enabled` the same way.
        // This mirrors the temporal-workflow-executor-plugin pattern.
        let probe: KeycloakIdpPluginEnabledProbe = ctx.config_or_default().map_err(|e| {
            anyhow::anyhow!("keycloak-idp-plugin: failed to read enabled flag: {e}")
        })?;
        if !probe.enabled {
            tracing::info!(
                module = "keycloak-idp-plugin",
                "disabled via config; skipping initialization"
            );
            return Ok(());
        }

        // Phase 2: `config_expanded` runs toolkit's `${VAR}` substitution over
        // fields marked `#[expand_vars]` — the static admin secrets resolve here
        // (DESIGN "Security and Data Protection"), symmetric with the AM DB DSN's `${PGPASSWORD}`.
        let mut cfg: KeycloakIdpPluginConfig = ctx
            .config_expanded()
            .map_err(|e| anyhow::anyhow!("keycloak-idp-plugin: failed to load config: {e}"))?;

        // DESIGN "Component Model": validate the SecretRef template at init by interpolating
        // against a 64-char synthetic realm name and feeding the result through
        // SecretRef::new (which enforces [A-Za-z0-9_-]+, ≤255 chars).
        let synthetic_realm = "a".repeat(64);
        let probe = cfg
            .keycloak
            .realm_admin
            .secret_ref_template
            .replace("{realm_name}", &synthetic_realm);
        SecretRef::new(&probe).map_err(|e| {
            anyhow::anyhow!(
                "keycloak-idp-plugin: secret_ref_template '{}' produces invalid SecretRef \
                 for synthetic realm of length 64: {e}",
                cfg.keycloak.realm_admin.secret_ref_template,
            )
        })?;

        cfg.service_account
            .validate()
            .map_err(|e| anyhow::anyhow!("keycloak-idp-plugin: {e}"))?;
        cfg.user_facade
            .validate()
            .map_err(|e| anyhow::anyhow!("keycloak-idp-plugin: {e}"))?;
        let realm_create_timeout_set = cfg.keycloak.realm_create_timeout_ms.is_some();
        let realm_create_timeout_ms = cfg
            .resolve_realm_create_timeout()
            .map_err(|e| anyhow::anyhow!("keycloak-idp-plugin: {e}"))?;
        let provision_timeout_ms = cfg.tenant_facade.provision_timeout_ms;
        if !realm_create_timeout_set {
            tracing::info!(
                target: "keycloak_idp_plugin.init",
                realm_create_timeout_ms,
                "keycloak.realm_create_timeout_ms is not set: using max(15000, \
                 http_request_timeout_ms), capped at half of tenant_facade.provision_timeout_ms"
            );
        } else if realm_create_timeout_crowds_budget(realm_create_timeout_ms, provision_timeout_ms)
        {
            tracing::warn!(
                target: "keycloak_idp_plugin.init",
                realm_create_timeout_ms,
                provision_timeout_ms,
                "keycloak.realm_create_timeout_ms is above half of \
                 tenant_facade.provision_timeout_ms: a slow realm create leaves little time to \
                 re-probe for the realm and finish provisioning, so it may end as a \
                 provisioning timeout"
            );
        }

        // An empty allowlist is legitimate ("no scope is requestable"), so
        // `validate` cannot reject it — but it is also what an operator who
        // simply forgot the key gets, and the symptom is every scoped create
        // answering 400 for a reason that reads as a caller bug. Say it once
        // at startup so the config, not the callers, is the first suspect.
        if cfg.service_account.scope_allowlist.is_empty() {
            tracing::info!(
                target: "keycloak_idp_plugin.init",
                realm = %cfg.service_account.realm,
                "service_account.scope_allowlist is empty: no client scope is requestable, \
                 so every create carrying a non-empty `scopes` list will be rejected as \
                 invalid input; set the key if callers need scopes"
            );
        }

        // ---- Plugin-owned system ctx (DESIGN "Security and Data Protection"). ----
        let system_ctx = build_system_ctx(cfg.security_context.platform_tenant_id);

        // ---- CredStore unified client (credstore-sdk). ----
        let cs_client: Arc<dyn credstore_sdk::CredStoreClientV1> = ctx
            .client_hub()
            .get::<dyn credstore_sdk::CredStoreClientV1>()
            .map_err(|e| anyhow::anyhow!("keycloak-idp-plugin: get CredStoreClientV1: {e}"))?;
        let cs_reader = CredStoreReader::new(Arc::clone(&cs_client), Arc::clone(&system_ctx));
        let cs_writer = CredStoreWriter::new(cs_client, Arc::clone(&system_ctx));

        // ---- Metrics adapter + metadata codec. ----
        // One OTel-backed adapter owns every plugin instrument and
        // implements every port trait; per-facade DI takes typed
        // `Arc<dyn ...Port>` views below.
        let metrics_adapter =
            build_default_adapter(cfg.keycloak.metrics.drop_realm_label_at_cardinality);
        let tenant_metrics: Arc<dyn TenantLifecycleMetricsPort> = Arc::clone(&metrics_adapter) as _;
        let user_metrics: Arc<dyn UserOpMetricsPort> = Arc::clone(&metrics_adapter) as _;
        let credstore_metrics: Arc<dyn CredstoreMetricsPort> = Arc::clone(&metrics_adapter) as _;
        let metadata_metrics: Arc<dyn MetadataCodecMetricsPort> = Arc::clone(&metrics_adapter) as _;
        let failure_metrics: Arc<dyn FailureMetricsPort> = Arc::clone(&metrics_adapter) as _;
        let kc_metrics: Arc<dyn KcAdminMetricsPort> = Arc::clone(&metrics_adapter) as _;
        let sa_metrics: Arc<dyn SaOpMetricsPort> = Arc::clone(&metrics_adapter) as _;
        let codec = Arc::new(MetadataCodec);

        // ---- KC transport (reqwest-backed) + factory. ----
        // Transport construction is async because the optional TLS CA bundle
        // resolution funnels through `CredStoreReader::get`.
        let transport = Arc::new(
            ReqwestKcTransport::from_config(&cfg.keycloak, &cs_reader)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("keycloak-idp-plugin: KC transport init failed: {e}")
                })?,
        );
        let kc_factory = Arc::new(KeycloakAdminClientFactory::new(
            cfg.keycloak.clone(),
            transport,
            cs_reader.clone(),
            kc_metrics,
        ));

        // Pre-warm bootstrap admin token per DESIGN "Component Model" init lifecycle.
        // DESIGN "Component Model": init fails fast if the token endpoint is unreachable.
        // Note: a missing/empty `${VAR}` referenced from `client_secret` /
        // `default_shared_realm_secret` is caught earlier by
        // `ctx.config_expanded()` above.
        //
        // Bounded retry inside this init absorbs transient k8s-deploy-ordering
        // races (KC pod not yet `Ready`, DNS still propagating) without
        // bouncing the whole orchestrator-level `idp_wait_timeout: 15m` loop
        // and re-running every module's init. Budget is operator-tunable via
        // `keycloak.bootstrap_pre_warm.{max_attempts, backoff}` — defaults
        // (5 attempts × 3s backoff) give `~12s of pure backoff + up to ~25s of
        // attempt time = ~37s worst case` before init bails. Beyond that the
        // orchestrator's outer retry takes over.
        let pre_warm_cfg = &cfg.keycloak.bootstrap_pre_warm;
        pre_warm_bootstrap_admin_with_retry(
            &kc_factory,
            pre_warm_cfg.max_attempts,
            pre_warm_cfg.backoff,
        )
        .await?;

        // ---- Facades. ----
        // Build the service-account facade first because tenant deprovision
        // requires its purge port at construction time. Omitting the cascade
        // is therefore a compile-time wiring error, never a silent no-op.
        let sa_facade = Arc::new(ServiceAccountFacade::new(
            cfg.service_account.clone(),
            Arc::clone(&kc_factory),
            sa_metrics,
            Arc::clone(&failure_metrics),
        ));
        let tenant_facade = Arc::new(TenantFacade::new(
            cfg.tenant_facade.clone(),
            cfg.keycloak.realm_admin.clone(),
            Arc::clone(&kc_factory),
            Arc::clone(&codec),
            cs_writer,
            Arc::clone(&tenant_metrics),
            Arc::clone(&credstore_metrics),
            Arc::clone(&metadata_metrics),
            Arc::clone(&failure_metrics),
            Arc::clone(&sa_facade) as Arc<dyn TenantAccountPurgeHook>,
        ));
        let user_facade = Arc::new(UserFacade::new(
            cfg.user_facade.clone(),
            cfg.keycloak.realm_admin.clone(),
            Arc::clone(&kc_factory),
            Arc::clone(&codec),
            Arc::clone(&user_metrics),
            Arc::clone(&metadata_metrics),
            Arc::clone(&failure_metrics),
        ));

        // The plugin keeps a copy of a tenant's name (a created realm's
        // display name); this hook replaces it when AM erases the name.
        let hook: Arc<dyn PrincipalLifecycleHookV1> = Arc::new(KeycloakLifecycleHook {
            tenant_facade: Arc::clone(&tenant_facade),
        });

        let plugin = Arc::new(KeycloakIdpPlugin {
            tenant_facade,
            user_facade,
            codec: Arc::clone(&codec),
            sa_facade,
        });

        // No separate machine-identity registration: the service-account
        // methods are part of `IdpPluginClient`, so the single scoped
        // registration below carries them along with tenant and user
        // lifecycle. AM resolves one client for all three halves.
        //
        // The instance was admitted before `init`: bind the scoped client to
        // it, as the admitted manifest lists it. AM resolves it via
        // `ClientHub::get_scoped::<dyn IdpPluginClient>` after selecting this
        // instance through `choose_plugin_instance`.
        let plugin_dyn: Arc<dyn IdpPluginClient> = plugin;
        bind_plugin_instances::<IdpPluginSpecV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &plugin_dyn,
        )?;
        // AM discovers hooks on every delivery, so binding after its init
        // is fine.
        bind_plugin_instances::<PrincipalLifecycleHookSpecV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &hook,
        )?;

        tracing::info!(
            module = "keycloak-idp-plugin",
            keycloak_base_url = %cfg.keycloak.base_url,
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "registered scoped IdpPluginClient (tenant, user, and machine-identity halves) \
             and principal-lifecycle hook"
        );

        Ok(())
    }
}

/// Decide whether a pre-warm failure deserves another attempt.
///
/// The retry loop exists to absorb deploy-ordering transients (KC pod not
/// yet `Ready`, `OpenBao` still warming up). Errors that are guaranteed to
/// reproduce — bad `client_secret`, missing realm, broken base URL —
/// MUST fast-bail so init surfaces the real cause within milliseconds
/// instead of burning the full retry budget on a futile poll.
fn is_pre_warm_retryable(err: &crate::domain::error::PluginError) -> bool {
    use crate::domain::error::PluginError;
    match err {
        // KC token endpoint: 5xx + 429 transient, transport/timeout transient,
        // 4xx-non-429 permanent (invalid_client, unauthorized_client, etc.).
        PluginError::KcRest { status, .. } => status.is_retryable(),
        // OpenBao readiness lag is a real deploy-ordering transient — keycloak-idp
        // pods sometimes win the readiness race against credstore. Retry.
        PluginError::CredStoreRead { .. } => true,
        // Anything else reaching this path (`Config` from a malformed base URL,
        // etc.) is operator misconfiguration and will not heal on its own.
        _ => false,
    }
}

/// Pre-warm the bootstrap-admin token cache with bounded retry. Each
/// failure logs WARN with attempt count + the underlying error; the
/// final error (if budget exhausts) is annotated with the attempt
/// total so it's distinguishable from a single-shot failure in logs /
/// support tickets. Permanent failures (4xx-non-429, malformed base URL)
/// bail on the first attempt — see [`is_pre_warm_retryable`]. Budget is
/// caller-supplied (operator-tunable via
/// [`crate::config::BootstrapPreWarmConfig`]); tests pass scaled-down
/// values so they don't hold the runtime for the full production budget.
#[allow(
    clippy::cognitive_complexity,
    reason = "single retry loop whose per-attempt tracing (attempt count, outcome, budget) is the operator-facing contract; splitting it would separate the log fields from the branch that emits them"
)]
async fn pre_warm_bootstrap_admin_with_retry(
    kc_factory: &KeycloakAdminClientFactory,
    max_attempts: u32,
    backoff: std::time::Duration,
) -> anyhow::Result<()> {
    let mut last_err: Option<(u32, crate::domain::error::PluginError)> = None;
    for attempt in 1..=max_attempts {
        match kc_factory.bootstrap_client().await {
            Ok(_) => {
                if attempt > 1 {
                    tracing::info!(
                        target: "keycloak_idp_plugin.init",
                        attempt,
                        "bootstrap admin pre-warm succeeded after retry"
                    );
                }
                return Ok(());
            }
            Err(e) => {
                let retryable = is_pre_warm_retryable(&e);
                tracing::warn!(
                    target: "keycloak_idp_plugin.init",
                    attempt,
                    max_attempts,
                    error = %e,
                    retryable,
                    "bootstrap admin pre-warm failed"
                );
                last_err = Some((attempt, e));
                // Fast-bail on permanent failures: another sleep+attempt
                // against the same broken credential / missing realm cannot
                // recover. Surface the real error to the operator now.
                if !retryable {
                    break;
                }
                if attempt < max_attempts {
                    tokio::time::sleep(backoff).await;
                }
            }
        }
    }
    let (attempts_used, final_err) = last_err.unwrap_or_else(|| {
        // Unreachable: the loop above only exits via `return Ok(())` on
        // success or by recording an error into `last_err`. The
        // `unwrap_or_else` here exists purely to satisfy clippy's
        // `expect_used` lint without changing program behaviour.
        (
            0,
            crate::domain::error::PluginError::Config {
                detail: "internal: pre_warm retry loop exhausted with no recorded error".to_owned(),
            },
        )
    });
    Err(anyhow::anyhow!(
        "keycloak-idp-plugin: bootstrap admin pre-warm bailed after {attempts_used}/{max_attempts} attempt(s) ({backoff:?} backoff between attempts); last error: {final_err}"
    ))
}

#[cfg(test)]
#[path = "module_tests.rs"]
mod module_tests;
