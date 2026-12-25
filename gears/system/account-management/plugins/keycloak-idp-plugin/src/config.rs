//! Plugin configuration.
//!
//! Per DESIGN "Security and Data Protection", static admin creds
//! (`bootstrap_admin.client_secret`,
//! `realm_admin.default_shared_realm_secret`) are templated `${VAR}` strings
//! resolved at config-load time via toolkit's `ExpandVars` (symmetric with the
//! AM DB DSN's `${PGPASSWORD}` substitution). Operators may also inline a
//! literal value. Per-realm dynamic secrets for `Adopted` / `Created` use the
//! `realm_admin.secret_ref_template`.

use std::time::Duration;

use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use toolkit::var_expand::{ExpandVars as ExpandVarsTrait, ExpandVarsError};
use toolkit_gts::gts_id;
use toolkit_macros::ExpandVars;
use url::Url;
use uuid::Uuid;

use crate::domain::error::PluginError;

/// Wrapper around a config string whose final value is a secret.
///
/// Holds a plain `String` for `Deserialize` + `ExpandVars` compatibility
/// (toolkit's macro derives env-var substitution on `String` fields and
/// teaching it about `secrecy::SecretString` is out of scope), but
/// suppresses every accidental leak surface around it:
///
/// * No `Display` impl — `format!("{}", secret)` won't compile.
/// * `Debug` emits `<redacted>`, so `anyhow!("{:?}", config)` /
///   panic-formatter dumps don't print the resolved value.
/// * No `Serialize`, no `PartialEq` — secret bytes never leak through a
///   `to_yaml()` / config-snapshot path or an assertion message.
/// * The only read accessor is [`Self::expose`] (deliberately verbose
///   so every leak site is grep-able) plus
///   [`Self::clone_into_secret_string`] which moves the value behind
///   the `secrecy` opaque-debug guarantee at the factory boundary.
///
/// The newtype implements [`ExpandVarsTrait`] manually so the
/// `#[expand_vars]` derive on its parent struct keeps working —
/// substitution happens on the inner `String` before any consumer
/// sees the value.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct SecretFromEnv(String);

impl SecretFromEnv {
    /// Read the resolved secret bytes. Use **only** at boundaries that
    /// hand the value to a `secrecy`-protected sink — typically
    /// [`Self::clone_into_secret_string`] is what you want.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Clone the resolved secret into a [`SecretString`] for downstream
    /// `secrecy`-tracked usage (factory caches, token POST bodies,
    /// realm-admin source enum). The intermediate `String` lives only
    /// on this function's stack.
    #[must_use]
    pub fn clone_into_secret_string(&self) -> SecretString {
        SecretString::from(self.0.clone())
    }

    /// Construct from an unexpanded literal. Crate-private and named to
    /// stand out at call sites — production code MUST go through
    /// `Deserialize` + `ExpandVars` so `${VAR}` placeholders are
    /// substituted before any consumer sees the value. The only legitimate
    /// callers today are unit-test fixtures + `domain::test_support`.
    ///
    /// The `#[cfg_attr(not(test), allow(dead_code))]` keeps the function
    /// callable from `#[cfg(test)]` modules (where it's the test-fixture
    /// entry point) without tripping `dead_code` in production builds.
    /// The function itself is NOT `#[cfg(test)]`-gated so DE1101
    /// (tests-in-separate-files) doesn't see it as inline test code
    /// alongside the companion `config_tests.rs`.
    #[doc(hidden)]
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn from_literal_unchecked(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl std::fmt::Debug for SecretFromEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl ExpandVarsTrait for SecretFromEnv {
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        self.0.expand_vars()
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackoffKind {
    #[default]
    Exponential,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JitterKind {
    #[default]
    Full,
    None,
}

/// HTTP retry policy for Keycloak Admin REST. Applied to 5xx / 429 / transport
/// errors only — 4xx (other than 429) and 2xx return immediately. Per DESIGN "Component Model".
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpRetryPolicy {
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default)]
    pub backoff: BackoffKind,
    #[serde(default)]
    pub jitter: JitterKind,
    #[serde(default = "default_initial_backoff_ms")]
    pub initial_backoff_ms: u64,
    #[serde(default = "default_max_backoff_ms")]
    pub max_backoff_ms: u64,
}

fn default_max_retries() -> u32 {
    3
}
fn default_initial_backoff_ms() -> u64 {
    100
}
fn default_max_backoff_ms() -> u64 {
    5_000
}

impl Default for HttpRetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: default_max_retries(),
            backoff: BackoffKind::default(),
            jitter: JitterKind::default(),
            initial_backoff_ms: default_initial_backoff_ms(),
            max_backoff_ms: default_max_backoff_ms(),
        }
    }
}

/// Lightweight probe struct used to read the `enabled` flag without requiring
/// all mandatory Keycloak fields to be present. Deserialization of
/// [`KeycloakIdpPluginConfig`] is only attempted when the flag is `true`.
///
/// This mirrors the pattern used by `temporal-workflow-executor-plugin`: read
/// `enabled` via `ctx.config_or_default::<KeycloakIdpPluginEnabledProbe>()`, then
/// proceed with the full config parse only when enabled. Without a `config`
/// section the derived `Default` applies and the plugin stays disabled; a
/// present section enables it unless it sets `enabled: false`.
#[derive(Debug, Default, Deserialize)]
pub struct KeycloakIdpPluginEnabledProbe {
    /// When `false` the module skips full init. Defaults to `true` within a
    /// present `config` section.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

/// The GTS publication's view of the configuration: whether the plugin is
/// enabled, and the vendor and priority of its instance. Config-only: it
/// reads no secret and needs no Keycloak or `CredStore`, so the runtime builds
/// the manifest before any `init`. Defaults match [`KeycloakIdpPluginConfig`],
/// and `enabled` follows [`KeycloakIdpPluginEnabledProbe`]: without a `config`
/// section nothing is published, as `init` binds nothing.
#[derive(Debug, Deserialize)]
pub struct KeycloakIdpPluginInstanceProbe {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_vendor")]
    pub vendor: String,
    #[serde(default = "default_priority")]
    pub priority: i16,
}

/// The probe without a `config` section: disabled, as
/// [`KeycloakIdpPluginEnabledProbe`]'s derived `Default`.
impl Default for KeycloakIdpPluginInstanceProbe {
    fn default() -> Self {
        Self {
            enabled: KeycloakIdpPluginEnabledProbe::default().enabled,
            vendor: default_vendor(),
            priority: default_priority(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct KeycloakIdpPluginConfig {
    pub security_context: SecurityContextConfig,
    #[expand_vars]
    pub keycloak: KeycloakConfig,
    pub tenant_facade: TenantFacadeConfig,
    pub user_facade: UserFacadeConfig,
    /// Machine-identity lifecycle configuration (confidential OIDC clients).
    #[serde(default)]
    pub service_account: ServiceAccountConfig,

    /// Vendor name advertised on the `PluginV1<IdpPluginSpecV1>`
    /// instance this module publishes to types-registry, and the key
    /// AM's `choose_plugin_instance` filter matches against
    /// `cfg.idp.vendor` to pick a candidate. Defaults to
    /// `"keycloak"` — deploys that want this plugin to win
    /// selection MUST set `account-management.idp.vendor = "keycloak"`
    /// to align, otherwise AM falls back per `idp.required`.
    #[serde(default = "default_vendor")]
    pub vendor: String,

    /// Plugin selection priority — lower wins on tie-breaks within
    /// the same vendor. Defaults to `50` (lower than
    /// `static-idp-plugin`'s `100`) so an environment that publishes
    /// both under `vendor = "keycloak"` (e.g. a transitional canary
    /// with two keycloak-idp-plugin versions) deterministically picks the
    /// newer one if it pins a lower number, while leaving headroom
    /// for emergency "force this plugin to win" overrides via
    /// `i16::MIN`.
    #[serde(default = "default_priority")]
    pub priority: i16,
}

impl KeycloakIdpPluginConfig {
    /// Init-time resolution of `keycloak.realm_create_timeout_ms`, a timeout
    /// that spans two sections: the realm-create request must fit inside the
    /// provision saga that sends it. A create allowed to run for the whole
    /// saga budget would leave no time to re-probe for the realm or to finish
    /// the saga after it, so every slow create would end as a saga timeout.
    ///
    /// An operator-set value is kept if it is non-zero and below
    /// `tenant_facade.provision_timeout_ms`; init warns when it is above half
    /// of that budget (see [`realm_create_timeout_crowds_budget`]). An unset
    /// key never fails, so a
    /// deployment that predates the key still starts after an upgrade: it
    /// takes the value of [`derived_realm_create_timeout_ms`]. Afterwards the
    /// field holds the value in use, so everything built from this config
    /// reads one concrete timeout.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::Config`] if an operator-set
    /// `keycloak.realm_create_timeout_ms` is zero or not below
    /// `tenant_facade.provision_timeout_ms`.
    pub(crate) fn resolve_realm_create_timeout(&mut self) -> Result<u64, PluginError> {
        let provision = self.tenant_facade.provision_timeout_ms;
        let resolved = match self.keycloak.realm_create_timeout_ms {
            Some(set) if set == 0 || set >= provision => {
                return Err(PluginError::Config {
                    detail: format!(
                        "keycloak.realm_create_timeout_ms ({set}) must be non-zero and below \
                         tenant_facade.provision_timeout_ms ({provision})"
                    ),
                });
            }
            Some(set) => set,
            None => {
                derived_realm_create_timeout_ms(self.keycloak.http_request_timeout_ms, provision)
            }
        };
        self.keycloak.realm_create_timeout_ms = Some(resolved);
        Ok(resolved)
    }
}

/// Whether an operator-set realm-create timeout takes more than half of the
/// provision budget. Allowed, since a create that needs that long can still
/// succeed, but a create that gets no answer then leaves little time to
/// re-probe for the realm, and one that succeeds late leaves little for the
/// steps after it, which can then end as the saga's timeout.
pub(crate) fn realm_create_timeout_crowds_budget(
    realm_create_timeout_ms: u64,
    provision_timeout_ms: u64,
) -> bool {
    // A doubled timeout that overflows `u64` is more than any budget.
    realm_create_timeout_ms
        .checked_mul(2)
        .is_none_or(|doubled| doubled > provision_timeout_ms)
}

/// Lower bound of the realm-create timeout derived for an unset
/// `keycloak.realm_create_timeout_ms`; with the default 30 s provision budget
/// it is also the derived value.
pub(crate) const REALM_CREATE_TIMEOUT_FLOOR_MS: u64 = 15_000;

/// The realm-create timeout for an unset `keycloak.realm_create_timeout_ms`:
/// at least [`REALM_CREATE_TIMEOUT_FLOOR_MS`], and at least
/// `http_request_timeout_ms`, so an operator who raised the client-wide
/// timeout to get slow creates through keeps that much; but never more than
/// half of `provision_timeout_ms`, which leaves the saga room to re-probe
/// and finish, and never zero.
pub(crate) fn derived_realm_create_timeout_ms(
    http_request_timeout_ms: u64,
    provision_timeout_ms: u64,
) -> u64 {
    #[expect(
        clippy::integer_division,
        reason = "halving a millisecond budget; rounding down is intended"
    )]
    let half_budget = provision_timeout_ms / 2;
    REALM_CREATE_TIMEOUT_FLOOR_MS
        .max(http_request_timeout_ms)
        .min(half_budget)
        .max(1)
}

fn default_vendor() -> String {
    "keycloak".to_owned()
}

const fn default_priority() -> i16 {
    50
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityContextConfig {
    /// Tenant under which the plugin owns its infrastructure secrets.
    ///
    /// Defaults to the platform **root** tenant (`…0001`, AM bootstrap's
    /// "Platform" tenant). This MUST be a REAL tenant: credstore's own-tenant
    /// gate (`scope_includes_tenant`) checks that the secret's owning tenant
    /// falls inside the plugin's RBAC-granted scope. The nil UUID is not a real
    /// tenant — it is in no grant's materialized subtree — so it fails the gate
    /// (`AccessDenied` on every dedicated-realm secret write). The root tenant
    /// is the correct platform-scope home and is covered by the plugin's
    /// Credstore Secret Operator grant.
    #[serde(default = "default_platform_tenant_id")]
    pub platform_tenant_id: Uuid,
}

/// Platform root tenant id — AM bootstrap's stable root ("Platform") tenant.
/// The plugin's infrastructure secrets are owned here so the credstore
/// own-tenant gate passes under the plugin's Credstore Secret Operator grant.
fn default_platform_tenant_id() -> Uuid {
    Uuid::from_u128(1)
}

#[derive(Debug, Clone, Deserialize, ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct KeycloakConfig {
    pub base_url: Url,
    #[expand_vars]
    pub bootstrap_admin: BootstrapAdminConfig,
    #[expand_vars]
    pub realm_admin: RealmAdminConfig,
    #[serde(default)]
    pub tls_ca_bundle_ref: Option<String>,
    #[serde(default = "default_token_safety_ms")]
    pub admin_token_lifetime_safety_ms: u64,
    #[serde(default = "default_http_timeout_ms")]
    pub http_request_timeout_ms: u64,
    /// Request timeout for `POST /admin/realms` alone; every other call keeps
    /// `http_request_timeout_ms`. A realm create gets slower as Keycloak holds
    /// more realms, and the POST is never retried, so the short client-wide
    /// timeout would drop a create that Keycloak still completes moments
    /// later. If set, it must be non-zero and below
    /// `tenant_facade.provision_timeout_ms`, and should not exceed half of it
    /// (init warns); if unset, init derives it (see
    /// [`KeycloakIdpPluginConfig::resolve_realm_create_timeout`]) and stores
    /// the result here. The derived value never exceeds half of the budget,
    /// even when `http_request_timeout_ms` does: a deployment that raised the
    /// client-wide timeout above that to get slow creates through must set
    /// this key to keep its longer create timeout.
    #[serde(default)]
    pub realm_create_timeout_ms: Option<u64>,
    /// Humantime string (e.g. `"30m"`) or `null` to disable. Reactive-401 is always on.
    #[serde(default, with = "humantime_serde")]
    pub credential_refresh_interval: Option<Duration>,
    /// HTTP retry policy applied to 5xx / 429 / transport errors (DESIGN "Component Model").
    #[serde(default)]
    pub http_retry_policy: HttpRetryPolicy,
    /// Metrics cardinality controls (DESIGN "Observability").
    #[serde(default)]
    pub metrics: KeycloakMetricsConfig,
    /// Init-time bootstrap-admin pre-warm retry budget (DESIGN "Component
    /// Model" init lifecycle). Operators with slow-starting KC pods
    /// can extend this without a code change; the defaults match the
    /// `~12s of backoff + per-attempt timeout` budget the runbook documents.
    #[serde(default)]
    pub bootstrap_pre_warm: BootstrapPreWarmConfig,
}

/// Bootstrap-admin pre-warm retry budget. `MAX_ATTEMPTS - 1` backoffs
/// apply BETWEEN attempts — the last attempt's failure is propagated
/// without an extra sleep.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapPreWarmConfig {
    /// Max attempts before init bails. Default `5`.
    #[serde(default = "default_pre_warm_max_attempts")]
    pub max_attempts: u32,
    /// Linear backoff between attempts. Humantime string (e.g. `"3s"`).
    /// Default `"3s"`.
    #[serde(default = "default_pre_warm_backoff", with = "humantime_serde")]
    pub backoff: Duration,
}

fn default_pre_warm_max_attempts() -> u32 {
    5
}
fn default_pre_warm_backoff() -> Duration {
    Duration::from_secs(3)
}

impl Default for BootstrapPreWarmConfig {
    fn default() -> Self {
        Self {
            max_attempts: default_pre_warm_max_attempts(),
            backoff: default_pre_warm_backoff(),
        }
    }
}

/// Metrics-specific configuration nested under `keycloak:` (DESIGN "Observability").
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeycloakMetricsConfig {
    /// Maximum number of distinct `realm_name` values that may appear as a
    /// metric label. Beyond the cap the label is dropped for realms not
    /// already recorded; the value is offered to the current tracing span
    /// as `realm.name`, which no in-crate span declares, so it is dropped
    /// rather than relocated. Default `500`. Set to `0` to disable (never
    /// drop).
    #[serde(default = "default_realm_label_cap")]
    pub drop_realm_label_at_cardinality: u32,
}

fn default_realm_label_cap() -> u32 {
    500
}

impl Default for KeycloakMetricsConfig {
    fn default() -> Self {
        Self {
            drop_realm_label_at_cardinality: default_realm_label_cap(),
        }
    }
}

fn default_token_safety_ms() -> u64 {
    30_000
}
fn default_http_timeout_ms() -> u64 {
    5_000
}

#[derive(Debug, Clone, Deserialize, ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct BootstrapAdminConfig {
    #[serde(default = "default_master_realm")]
    pub realm: String,
    #[serde(default = "default_bootstrap_client_id")]
    pub client_id: String,
    /// Bootstrap admin client secret. Supports `${VAR}` templating expanded at
    /// config-load time via toolkit's `ExpandVars` (DESIGN "Security and Data Protection") — symmetric
    /// with how the AM DB DSN handles `${PGPASSWORD}`. Operators may also
    /// inline a literal value.
    ///
    /// Wrapped in [`SecretFromEnv`] so `{:?}` / `Display` / `Serialize`
    /// surfaces don't leak the resolved value. The wrapper implements
    /// the workspace `ExpandVarsTrait` manually, so the `#[expand_vars]`
    /// derive on this struct keeps substituting `${VAR}` placeholders.
    #[expand_vars]
    pub client_secret: SecretFromEnv,
}

fn default_master_realm() -> String {
    "master".into()
}
fn default_bootstrap_client_id() -> String {
    "keycloak-idp-plugin-bootstrap".into()
}

#[derive(Debug, Clone, Deserialize, ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct RealmAdminConfig {
    #[serde(default = "default_realm_admin_client_id")]
    pub client_id_default: String,
    /// Default-shared-realm admin client secret. Supports `${VAR}` templating
    /// expanded at config-load time via toolkit's `ExpandVars` (DESIGN "Security and Data Protection").
    /// Operators may also inline a literal value.
    ///
    /// Wrapped in [`SecretFromEnv`] — see [`BootstrapAdminConfig::client_secret`]
    /// for the rationale (Debug-redacted, no Display / Serialize surface).
    #[expand_vars]
    pub default_shared_realm_secret: SecretFromEnv,
    /// `SecretRef` ID template for non-default-shared realms (Adopted / Created).
    /// Must yield a valid `SecretRef` (≤255 chars, `[A-Za-z0-9_-]+`).
    #[serde(default = "default_secret_ref_template")]
    pub secret_ref_template: String,
}

fn default_realm_admin_client_id() -> String {
    "keycloak-idp-plugin-realm-admin".into()
}
fn default_secret_ref_template() -> String {
    "keycloak-idp-realm-admin-{realm_name}-secret".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantFacadeConfig {
    /// Pass-through into Keycloak `RealmRepresentation` at `Created` provision time.
    #[serde(default)]
    pub realm_defaults: serde_json::Value,
    #[serde(default = "default_tenant_group_root")]
    pub tenant_group_root: String,
    /// Per-call upper bound on Keycloak Admin REST work (transport + retries) before
    /// returning `Ambiguous`. Per DESIGN "Interactions & Sequences".
    #[serde(default = "default_provision_timeout_ms")]
    pub provision_timeout_ms: u64,
}

fn default_tenant_group_root() -> String {
    "/tenants".into()
}

fn default_provision_timeout_ms() -> u64 {
    30_000
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserFacadeConfig {
    #[serde(default = "default_user_required_actions")]
    pub default_user_required_actions: Vec<String>,
    #[serde(default = "default_list_limit")]
    pub list_users_page_limit_default: u32,
    #[serde(default = "default_list_limit_max")]
    pub list_users_page_limit_max: u32,
    #[serde(default = "default_session_revoke")]
    pub session_revoke_on_deprovision: bool,
    /// Values of the `user_type` attribute that mark a user besides
    /// [`PROVISIONED_USER_TYPE`], for realms whose users are not all created
    /// by this plugin. Keep it equal to what the authentication side accepts
    /// as a user: `get_user` refuses a record with any other type. A record
    /// without a type needs no entry here: `get_user` returns it if the user
    /// is in the tenant group.
    #[serde(default)]
    pub additional_user_types: Vec<String>,
}

/// Value of the `user_type` attribute on every user this plugin creates.
pub const PROVISIONED_USER_TYPE: &str = "user";

impl UserFacadeConfig {
    /// Whether a record with this `user_type` is a user.
    pub(crate) fn admits_user_type(&self, user_type: &str) -> bool {
        user_type == PROVISIONED_USER_TYPE
            || self
                .additional_user_types
                .iter()
                .any(|admitted| admitted == user_type)
    }

    /// Init-time validation; called from module init.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::Config`] if an entry of
    /// [`Self::additional_user_types`] is blank, has surrounding whitespace
    /// (it could never match a stored value) or is a service-account type.
    pub(crate) fn validate(&self) -> Result<(), PluginError> {
        for user_type in &self.additional_user_types {
            if user_type.is_empty() || user_type.trim() != user_type {
                return Err(PluginError::Config {
                    detail: format!(
                        "user_facade.additional_user_types: '{user_type}' must be non-empty \
                         and without surrounding whitespace"
                    ),
                });
            }
            if is_service_type(user_type) {
                return Err(PluginError::Config {
                    detail: format!(
                        "user_facade.additional_user_types: '{user_type}' is a \
                         service-account type and cannot be admitted as a user"
                    ),
                });
            }
        }
        Ok(())
    }
}

fn default_user_required_actions() -> Vec<String> {
    vec!["VERIFY_EMAIL".into()]
}
fn default_list_limit() -> u32 {
    50
}
fn default_list_limit_max() -> u32 {
    200
}
fn default_session_revoke() -> bool {
    true
}

/// GTS id of the subject type a service-account user authenticates as.
///
/// The subject axis is `{user, service}` (see
/// `toolkit_security::SecurityContext::subject_type`); this is the fixed
/// `service` arm stamped on every service-account user. It is deliberately
/// not configurable: there is only one legal value. The constant also gives
/// [`crate::domain::system_actor::SUBJECT_TYPE`] one literal to alias instead
/// of a second copy to keep in sync.
///
/// # Registration status
///
/// Deliberately **not** a registered GTS type, and neither is the `user`
/// arm: nothing in this workspace declares a `cf.core.security.*` type
/// schema, and `gts_id!` only constructs and shape-checks the id at compile
/// time. Registration is load-bearing for *resource* types — RBAC validates
/// a role's `target_type` against the schema inventory, which is why
/// `account_management_sdk::SERVICE_ACCOUNT_RESOURCE_TYPE` **is** registered
/// — but no consumer validates a *subject* type, so there is no inventory
/// for this id to be absent from. The namespace convention is owned by
/// `docs/arch/authorization/DESIGN.md`; the `user` arm's precedent is
/// `oidc-authn-plugin`'s `s2s_oauth.default_subject_type`.
///
/// The value does reach issued tokens via realm-default usermodel-attribute
/// mappers, so treat it as a wire value regardless — see
/// [`crate::domain::system_actor::SUBJECT_TYPE`].
///
/// Changing it does **not** invalidate already-provisioned accounts:
/// service-account health is keyed on the *presence* of the `user_type`
/// marker, never on its equality with this constant, so an account minted
/// under a previous value stays rotatable. See
/// `ServiceAccountFacade::sa_user` for why.
pub const SUBJECT_SERVICE_TYPE: &str = gts_id!("cf.core.security.subject_service.v1~");

/// Every `user_type` value that marks a service account: the current one and
/// the value that older accounts still carry. An account keeps the value it
/// was created with, so a value never leaves this list while such accounts
/// can exist.
const SERVICE_TYPES: [&str; 2] = [
    SUBJECT_SERVICE_TYPE,
    gts_id!("cf.core.security.subject_service_principal.v1~"),
];

/// Whether a record with this `user_type` is a service account.
pub(crate) fn is_service_type(user_type: &str) -> bool {
    SERVICE_TYPES.contains(&user_type)
}

/// `service_account` — tenant-scoped machine-identity lifecycle
/// (confidential `client_credentials` clients in the platform realm).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServiceAccountConfig {
    /// Realm hosting service-account clients. MUST name the shared
    /// realm whose issuer tenants trust (the same realm configured at
    /// AM bootstrap as `root_tenant_metadata.realm_name`) — the two
    /// keys have no cross-validation, keep them in sync.
    pub realm: String,
    /// Client scopes a caller may request.
    ///
    /// Fail-closed, and it defaults to EMPTY. Because the whole section
    /// carries `#[serde(default)]` (see
    /// `KeycloakIdpPluginConfig::service_account`), a deployment that
    /// omits it gets an empty allowlist, and then EVERY create carrying a
    /// non-empty `scopes` list is rejected with `SaInvalidInput` (AM: 400)
    /// until the key is set. That is the correct default — an unlisted
    /// scope must never be attachable — but it is a silent one, so a
    /// deployment whose callers request scopes MUST configure this key
    /// explicitly. `validate` cannot reject the empty case: "no scope is
    /// requestable" is a legitimate configuration, so the miswiring is
    /// surfaced as a startup log line at the `module.rs` init site
    /// instead. Mirrors the same caveat on [`Self::realm`].
    ///
    /// Every listed name must also EXIST in [`Self::realm`] — an
    /// allowlisted-but-absent scope is a `PluginError::Config` at first
    /// use, not at init (see `ServiceAccountFacade::resolve_scopes`).
    pub scope_allowlist: Vec<String>,
    /// Max service-account clients per tenant. Best-effort cap (no
    /// cross-replica serialization): concurrent creates may briefly
    /// overshoot; not a security boundary.
    pub per_tenant_quota: u32,
}

impl Default for ServiceAccountConfig {
    fn default() -> Self {
        Self {
            realm: "platform".into(),
            scope_allowlist: Vec::new(),
            per_tenant_quota: 10,
        }
    }
}

impl ServiceAccountConfig {
    /// Init-time validation; called from module init.
    ///
    /// `realm` cannot be cross-validated against AM's shared realm here — that
    /// value lives in account-management's bootstrap config, not this plugin's.
    /// The field defaults to `platform` when the section is omitted (see the
    /// `#[serde(default)]` on `KeycloakIdpPluginConfig::service_account`), so a
    /// deployment on a non-`platform` shared realm MUST set `realm` explicitly
    /// or accounts are created/purged against the wrong realm. The check
    /// below only rejects an explicitly blank value.
    ///
    /// [`Self::scope_allowlist`] carries the same shape of caveat and is
    /// likewise not checked here: an empty allowlist means "no scope is
    /// requestable", which is a legitimate configuration and so cannot be
    /// an init-time error. It is reported as a startup log line at the
    /// `module.rs` init site instead, because the failure it produces
    /// otherwise — every scoped create answering 400 — reads as a caller
    /// bug rather than as missing configuration.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::Config`] if `realm` is blank.
    pub(crate) fn validate(&self) -> Result<(), PluginError> {
        if self.realm.trim().is_empty() {
            return Err(PluginError::Config {
                detail: "service_account.realm must be a non-empty realm name (the shared realm \
                         whose issuer tenants trust \u{2014} keep in sync with account-management \
                         bootstrap.root_tenant_metadata.realm_name)"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod config_tests;
