//! GTS resource type identifiers for Account Management.
//!
//! Single source of truth for the AM resource-type strings used in:
//!
//! * PEP `ResourceType.name` for authorization decisions (consumed by
//!   `service::pep::TENANT` and friends in the impl crate).
//! * `resource_type` field on [`crate::AccountManagementError`]
//!   variants (`NotFound`, `FailedPrecondition`) and on the canonical
//!   envelope they lift to at the REST boundary.
//! * Future cross-gear event consumers and sibling gears that
//!   pattern-match on AM-emitted events (event-bus contract TBD) —
//!   depending on this SDK instead of the impl crate keeps consumer
//!   build graphs slim.
//!
//! Strings follow the AM-specific GTS namespace convention from
//! `gears/system/account-management/docs/DESIGN.md` (PEP table).
//!
//! Mirrors the `gts` gear layout used by `resource-group-sdk` —
//! see `account_management_sdk::lib` rationale for the SDK split.
//!
//! # Note on `#[resource_error]` macro arguments
//!
//! Use the marker form `#[resource_error(gts_id!("..."))]` in impl
//! crates so IDs flow through the same toolkit GTS macro path.

/// AM Tenant resource. Used for PEP authorization on the `tenants`
/// table and as the `resource_type` field on tenant-scoped canonical
/// errors (e.g. `tenant {id} not found` → 404).
pub const TENANT_RESOURCE_TYPE: &str = gts_id!("cf.core.am.tenant.v1~");

/// AM `TenantMetadata` resource. Used for every canonical error
/// raised by the metadata surface — both "schema not registered" and
/// "entry not found" collapse to this single `resource_type` per the
/// unified-404 contract; `resource_name` carries the chained
/// `type_id` string the caller supplied so consumers can still see
/// **which** schema was involved without needing a separate
/// `resource_type` discriminator.
pub const TENANT_METADATA_RESOURCE_TYPE: &str = gts_id!("cf.core.am.tenant_metadata.v1~");

/// AM `ConversionRequest` resource. Used for canonical errors raised
/// by the conversion-request feature and for the future PEP gate on
/// conversion read / approve / reject endpoints.
pub const CONVERSION_REQUEST_RESOURCE_TYPE: &str = gts_id!("cf.core.am.conversion_request.v1~");

/// AM `IdpUser` resource projection. Mirror of the
/// `gts.cf.core.am.user.v1~` JSON Schema declared in
/// `gears/system/account-management/docs/schemas/user.v1.schema.json`
/// and produced by [`crate::IdpUser`]. Surfaces as the `resource_type`
/// on user-scoped canonical errors raised by the user-operations
/// feature (`feature-idp-user-operations-contract`) and on users' Resource Group
/// memberships.
pub const USER_RESOURCE_TYPE: &str = gts_id!("cf.core.am.user.v1~");

/// AM **service account** resource — the tenant-scoped machine
/// identity RBAC/PEP authorizes provision / list / rotate / revoke
/// against, and the `resource_type` on service-account canonical
/// errors (`feature-service-accounts`).
///
/// Deliberately NOT folded into [`USER_RESOURCE_TYPE`]: a service
/// account is an `IdP` client plus service-account subject with its
/// own lifecycle (secret rotation) and no AM user record. Sharing the
/// user type would let "manage users" silently grant machine-credential
/// minting.
///
/// Also distinct from the service-account *subject* type
/// (`cf.core.security.subject_service.v1~`): that is what the account
/// IS when it authenticates; this is what RBAC protects when it is
/// managed. The two live in separate namespaces (`cf.core.am` vs
/// `cf.core.security`) and are compared for equality wherever either is
/// classified, so neither can stand in for the other.
pub const SERVICE_ACCOUNT_RESOURCE_TYPE: &str = gts_id!("cf.core.am.service_account.v1~");

/// AM **user group** resource: a group of users that AM owns and stores
/// itself. RBAC/PEP authorizes create / read / list / update / delete
/// against it.
///
/// It is the `resource_type` of the errors about a stored group: not found,
/// a missing or stale version, a taken name, a group that is being deleted,
/// and a reused idempotency key. A request that fails validation and a write
/// that ran out of retries carry [`TENANT_RESOURCE_TYPE`], like the rest of
/// AM. Over REST, a body with a syntax error and the 413 and 415 answers
/// carry the request type of the `ToolKit`.
///
/// Not to be confused with [`USER_GROUP_RG_TYPE_CODE`], the type of the
/// groups that Resource Group stores.
pub const USER_GROUP_RESOURCE_TYPE: &str = gts_id!("cf.core.am.user_group.v1~");

/// AM **user group membership** resource: the links between users and the
/// groups of [`USER_GROUP_RESOURCE_TYPE`]. RBAC/PEP authorizes add / remove /
/// list against it. A right to change a group is no right to change its
/// members.
///
/// Errors about a member do not carry it. They are about the group
/// ([`USER_GROUP_RESOURCE_TYPE`]) or the user ([`USER_RESOURCE_TYPE`]).
pub const USER_GROUP_MEMBERSHIP_RESOURCE_TYPE: &str =
    gts_id!("cf.core.am.user_group_membership.v1~");

/// Registry-owned RG type identifier for the AM user-group **container** type.
///
/// Used by:
///
/// * `ResourceGroupClient::list_groups($filter=type eq <this>)` -- to
///   list user-groups (optionally combined with `tenant_id eq <t>`).
/// * `ResourceGroupClient::create_group({code: <this>, ...})` -- to
///   create a new user-group instance.
/// * AM's `UserGroupTypeV1` GTS declaration, published with AM's
///   types-registry manifest.
///
/// The string lives in RG's type namespace (`gts.cf.core.rg.group.v2~`
/// prefix), which Resource Group requires of every group type.
pub const USER_GROUP_RG_TYPE_CODE: &str = gts_id!("cf.core.rg.group.v2~cf.core.am.user_group.v1~");

// ---------------------------------------------------------------------------
// AM base envelope schema registration
// ---------------------------------------------------------------------------
//
// Registered AM-owned base envelopes (published by AM from this crate's
// collector, which `toolkit_gts::local::gts_type_schema` populates alongside
// the process-wide inventory):
//
//   * `gts.cf.core.am.tenant_metadata.v1~` and
//     `gts.cf.core.am.tenant_type.v1~` -- the abstract trait-carrier
//     envelopes (below in this file) so vendor metadata / tenant_type
//     schemas deriving from them are admitted by `register_type_schemas`.
//     They use the gts-rust 0.10.0 `traits_schema` + `gts_abstract` macro
//     params to emit `x-gts-traits-schema` / `x-gts-abstract` from Rust
//     trait structs (no more hand-authored inline JSON).
//   * `gts.cf.core.am.user.v1~` -- resource metadata published via UserV1.
//     Fixed user commands validate locally through the SDK DTO methods.
//
// Registered for RBAC authorizability (PEP target types):
//   * `tenant.v1~` -- registered via [`TenantV1`] with the existing id/name
//     resource shape. Fixed tenant commands validate through SDK DTO methods.
//   * `conversion_request.v1~` -- registered via [`ConversionRequestV1`] below,
//     with an id-only body.
//   * `user_group.v1~` -- registered via [`UserGroupV1`] below, with an
//     id-only body.
//   * `user_group_membership.v1~` -- registered via [`UserGroupMembershipV1`]
//     below, with an id-only body.

// ---------------------------------------------------------------------------
// AM resource type schema mirrors
// ---------------------------------------------------------------------------

use schemars::JsonSchema;
use toolkit::gts::PluginV1;
use toolkit_gts::local::gts_type_schema;
use toolkit_gts::{GtsTraitsSchema, gts_id};

/// GTS Type Schema mirror for the AM `IdpUser` resource type
/// (`gts.cf.core.am.user.v1~`).
///
/// This struct exists solely to register the AM user envelope into
/// the process-wide `toolkit_gts` inventory at compile time so the
/// `types-registry` boot path picks it up via
/// `all_inventory_type_schemas()`.
///
/// The catalogue entry supports the User resource type and its platform references.
/// Fixed create/patch commands use [`crate::IdpNewUser::validate`] and
/// [`crate::IdpUserPatch::validate`]; they do not validate partial User resources.
/// Username/profile length bounds below share the DTO constants. The existing
/// input-only email cap does not narrow the published User v1 resource schema.
///
/// Field shape mirrors `docs/schemas/user.v1.schema.json` for the profile
/// projection; command presence/clear semantics belong to the SDK DTOs. The `id` field is typed
/// [`gts::GtsInstanceId`] only because `gts-macros` requires base
/// structs to declare an `id: GtsInstanceId` (or a `gts_type:
/// GtsTypeId`) field; the real `IdpUser.id` is the IdP-issued UUID
/// per `cpt-cf-account-management-adr-idp-user-identity-source-of-truth`
/// and the AM-side validator does not inspect `id`, so the
/// generated-schema vs hand-authored docs divergence on the `id`
/// sub-schema has no functional impact.
///
/// Structural constraints (`minLength` / `maxLength` on the string
/// fields, `format: email`) are carried into the generated schema via
/// `#[schemars(...)]` field helpers below: `gts-macros` builds the
/// document from `schemars::schema_for!`, so the helpers ride straight
/// through (the derive is injected at struct level, so `legacy_derive_helpers`
/// never fires — see <https://github.com/GlobalTypeSystem/gts-rust/issues/86>).
/// `user_schema_constraints_tests` guards against regression.
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.am.user.v1~"),
    description = "Account Management user resource — IdP-issued user identity projection",
    properties = "id,username,email,display_name,first_name,last_name",
    base = true
)]
pub struct UserV1 {
    /// Required by `gts-macros` base-struct contract; not the same as
    /// the IdP-issued UUID carried by [`crate::IdpUser`].
    pub id: gts::GtsInstanceId,
    /// Login identifier.
    #[schemars(length(
        min = crate::user_validation::USER_TEXT_MIN_CHARS,
        max = crate::user_validation::USER_TEXT_MAX_CHARS
    ))]
    pub username: String,
    /// Optional contact email.
    #[schemars(extend("format" = "email"))]
    pub email: Option<String>,
    /// Optional display name.
    #[schemars(length(
        min = crate::user_validation::USER_TEXT_MIN_CHARS,
        max = crate::user_validation::USER_TEXT_MAX_CHARS
    ))]
    pub display_name: Option<String>,
    /// Optional given name (Keycloak `firstName`, OIDC `given_name`).
    #[schemars(length(
        min = crate::user_validation::USER_TEXT_MIN_CHARS,
        max = crate::user_validation::USER_TEXT_MAX_CHARS
    ))]
    pub first_name: Option<String>,
    /// Optional family name (Keycloak `lastName`, OIDC `family_name`).
    #[schemars(length(
        min = crate::user_validation::USER_TEXT_MIN_CHARS,
        max = crate::user_validation::USER_TEXT_MAX_CHARS
    ))]
    pub last_name: Option<String>,
}

// ---------------------------------------------------------------------------
// IdP provider plugin spec
// ---------------------------------------------------------------------------

/// GTS type definition for `IdP` provider plugin instances.
///
/// Each `IdP` plugin registers an instance of this type with its
/// vendor-specific instance ID. AM resolves the active plugin
/// through `ClientHub` keyed by the schema id below per
/// `cpt-cf-account-management-adr-idp-contract-separation` (ADR-0001).
///
/// Mirrors the established `AuthNResolverPluginSpecV1` pattern from
/// `cf-gears-authn-resolver-sdk::gts` so plugin discovery is
/// uniform across the Gears plugin contracts (`IdpPluginClient`,
/// `AuthNResolverPluginBackend`, `TenantResolverPluginClient`, …).
///
/// # Instance ID Format
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~<vendor>.<package>.idp.plugin.v1~
/// ```
///
/// # Example
///
/// ```ignore
/// use account_management_sdk::IdpPluginSpecV1;
/// use toolkit::gts::PluginV1;
///
/// // Plugin generates its instance ID
/// let instance_id = IdpPluginSpecV1::gts_make_instance_id(
///     "cf.builtin.keycloak_idp.plugin.v1",
/// );
///
/// // Plugin builds the registration record
/// let instance = PluginV1::<IdpPluginSpecV1> {
///     id: instance_id.clone(),
///     vendor: "constructorfabric".to_owned(),
///     priority: 100,
///     properties: IdpPluginSpecV1,
/// };
///
/// // Register with types-registry
/// // registry.register(vec![serde_json::to_value(&instance)?]).await?;
/// ```
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.idp.plugin.v1~"),
    description = "IdP provider plugin specification",
    properties = "",
)]
pub struct IdpPluginSpecV1;

// ---------------------------------------------------------------------------
// Principal-lifecycle hook plugin spec
// ---------------------------------------------------------------------------

/// GTS type definition for principal-lifecycle hook instances.
///
/// A gear that wants AM to tell it about user deletions and tenant name
/// erasures registers an instance of this type and a scoped
/// [`crate::PrincipalLifecycleHookV1`] client under the same instance id.
/// Unlike [`IdpPluginSpecV1`], which AM narrows to one plugin by vendor and
/// priority, every registered instance receives every event; `vendor` and
/// `priority` are recorded but play no part in delivery. See
/// [`crate::principal_lifecycle`] for the full contract.
///
/// # Instance ID Format
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~cf.core.am.principal_lifecycle_hook.v1~<vendor>.<package>.<namespace>.<type>.v<MAJOR>
/// ```
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.am.principal_lifecycle_hook.v1~"),
    description = "Account Management principal-lifecycle hook specification",
    properties = "",
)]
pub struct PrincipalLifecycleHookSpecV1;

// ---------------------------------------------------------------------------
// Tenant-lifecycle hook spec
// ---------------------------------------------------------------------------

/// GTS type definition for tenant-lifecycle hook instances.
///
/// A gear that owns something on a tenant's behalf registers an instance of
/// this type and a scoped [`crate::TenantLifecycleHookV1`] client under the
/// same instance id. Like [`PrincipalLifecycleHookSpecV1`], and unlike
/// [`IdpPluginSpecV1`], every registered instance is called: `vendor` and
/// `priority` are recorded but play no part in the calls. See
/// [`crate::tenant_lifecycle`] for the contract and why it carries no caller
/// identity.
///
/// # Instance ID Format
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~cf.core.am.tenant_lifecycle_hook.v1~<vendor>.<package>.<namespace>.<type>.v<MAJOR>
/// ```
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.am.tenant_lifecycle_hook.v1~"),
    description = "Account Management tenant-lifecycle hook specification",
    properties = "",
)]
pub struct TenantLifecycleHookSpecV1;

// ---------------------------------------------------------------------------
// User-group grant guard spec
// ---------------------------------------------------------------------------

/// GTS type definition for the instance that a grant authority publishes for
/// its [`crate::UserGroupGrantGuard`].
///
/// `assignment_policy` has no default: AM refuses to start with a guard that
/// does not declare it. `vendor` and `priority` are recorded but play no part.
/// See [`crate::user_group_grant`] for the registration and the contract.
///
/// # Instance ID Format
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~cf.core.am.user_group_grant_guard.v1~<vendor>.<package>.<namespace>.<type>.v<MAJOR>
/// ```
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.am.user_group_grant_guard.v1~"),
    description = "Account Management user-group grant guard specification",
    properties = "assignment_policy",
)]
pub struct UserGroupGrantGuardSpecV1 {
    /// What the right to assign a role to a group depends on.
    pub assignment_policy: crate::user_group_grant::AssignmentPolicy,
}

// ---------------------------------------------------------------------------
// PEP resource-type registrations (RBAC target_type authorizability)
// ---------------------------------------------------------------------------

/// GTS type-schema mirror for the AM **tenant** PEP resource
/// (`gts.cf.core.am.tenant.v1~`, enforced by `TenantService`'s `pep::TENANT`).
///
/// Registered so the RBAC role-definitions API can validate `target_type`
/// against the types-registry and the PDP can compile a tenant-scoped grant;
/// without it every tenant operation is denied (403) because no role can name
/// the type. The authorization tenant-scope binding comes from the impl
/// crate's `ResourceType` (`OWNER_TENANT_ID`), not from this schema body.
///
/// The published resource retains its name bounds. Fixed command fields use
/// SDK DTO validation independently of registry projections; shared constants
/// keep the existing resource bounds aligned without rebuilding JSON Schema.
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.am.tenant.v1~"),
    description = "Account Management tenant resource — RBAC/PEP target type",
    properties = "id,name",
    base = true
)]
pub struct TenantV1 {
    /// Required by the `gts-macros` base-struct contract; inert for
    /// authorization (RBAC only needs the type id known to the registry).
    pub id: gts::GtsInstanceId,
    /// Tenant display name; the same fixed bounds apply to command DTOs.
    #[schemars(length(
        min = crate::tenant_validation::TENANT_NAME_MIN_CHARS,
        max = crate::tenant_validation::TENANT_NAME_MAX_CHARS
    ))]
    pub name: String,
}

/// GTS type-schema mirror for the AM **service account** PEP resource
/// (`gts.cf.core.am.service_account.v1~`, enforced by
/// `ServiceAccountService`'s `pep::SERVICE_ACCOUNT`). See
/// [`TenantV1`] for the RBAC-authorizability rationale.
///
/// The body is `id`-only: authorization needs the type *id* known to the
/// registry (RBAC validates a role's `target_type` against it) and
/// nothing from the schema body — the tenant-scope binding comes from
/// the impl crate's `ResourceType` (`OWNER_TENANT_ID`). AM stores no
/// account rows, so there is no projection to mirror here either.
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.am.service_account.v1~"),
    description = "Account Management service account — tenant-scoped machine identity, RBAC/PEP target type",
    properties = "id",
    base = true
)]
pub struct ServiceAccountV1 {
    /// Required by the `gts-macros` base-struct contract; inert for authorization.
    pub id: gts::GtsInstanceId,
}

/// GTS type-schema mirror for the AM **user group** PEP resource
/// (`gts.cf.core.am.user_group.v1~`, enforced by `UserGroupService`'s
/// `pep::USER_GROUP`). See [`TenantV1`] for the RBAC-authorizability
/// rationale.
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.am.user_group.v1~"),
    description = "Account Management user group — tenant-owned group of users, RBAC/PEP target type",
    properties = "id",
    base = true
)]
pub struct UserGroupV1 {
    /// Required by the `gts-macros` base-struct contract; inert for authorization.
    pub id: gts::GtsInstanceId,
}

/// GTS type-schema mirror for the AM **user group membership** PEP resource
/// (`gts.cf.core.am.user_group_membership.v1~`, enforced by
/// `UserGroupMembershipService`'s `pep::USER_GROUP_MEMBERSHIP`). See
/// [`TenantV1`] for the RBAC-authorizability rationale.
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.am.user_group_membership.v1~"),
    description = "Account Management user group membership — links between users and tenant-owned user groups, RBAC/PEP target type",
    properties = "id",
    base = true
)]
pub struct UserGroupMembershipV1 {
    /// Required by the `gts-macros` base-struct contract; inert for authorization.
    pub id: gts::GtsInstanceId,
}

/// GTS type-schema mirror for the AM **conversion request** PEP resource
/// (`gts.cf.core.am.conversion_request.v1~`, enforced by `ConversionService`'s
/// `pep::CONVERSION`). See [`TenantV1`] for the RBAC-authorizability rationale.
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.am.conversion_request.v1~"),
    description = "Account Management tenant conversion-request resource — RBAC/PEP target type",
    properties = "id",
    base = true
)]
pub struct ConversionRequestV1 {
    /// Required by the `gts-macros` base-struct contract; inert for authorization.
    pub id: gts::GtsInstanceId,
}

// ---------------------------------------------------------------------------
// tenant_type.v1~ envelope
// ---------------------------------------------------------------------------

// Behavioural traits for `gts.cf.core.am.tenant_type.v1~` — emitted as
// the envelope's `x-gts-traits-schema`. NOTE: a `///` doc comment here
// would surface as a `description` on the emitted `x-gts-traits-schema`
// object (which the documented contract omits), so this stays a plain
// `//` comment. Field `///` docs ARE wanted — they become the per-trait
// `description`; `#[serde(default)]` yields the `default` keyword and
// drops the trait from `required`.
// Field docs are verbatim copies of the documented `docs/schemas/` trait
// contract (the drift guard asserts byte-equality), so they are prose,
// not rustdoc — suppress the markdown-backtick lint.
// A single `allowed_parent_types` entry: the GTS type identifier of a
// tenant type permitted as parent. The `x-gts-type-ref` extension makes the
// gts store validate each value is a `tenant_type.v1~`-derived type id
// when a derived tenant-type schema is registered. The prefix also
// permits same-type nesting (a type listing its own id); `/$id`
// self-reference is a different, exact-match construct and is not what
// we want here.
// `transparent` so the schema is just the inner string + the extension
// (no wrapper title) and the value serialises as a bare string.
#[derive(serde::Serialize, JsonSchema)]
#[serde(transparent)]
#[schemars(transparent, extend("x-gts-type-ref" = gts_id!("cf.core.am.tenant_type.v1~")))]
pub struct TenantTypeRef(pub String);

#[allow(clippy::doc_markdown)]
#[derive(JsonSchema, serde::Serialize, GtsTraitsSchema)]
#[serde(deny_unknown_fields)]
pub struct TenantTypeTraitsV1 {
    /// GTS type identifiers of tenant types allowed as parent. Empty array means no parent tenant type is allowed, so a tenant of this type cannot be created under any parent; it does not restrict which types may list this type as their parent. The root tenant type has allowed_parent_types: [] by convention.
    #[serde(default)]
    allowed_parent_types: Vec<TenantTypeRef>,
    /// Whether tenants of this type typically require dedicated IdP-side resources. Account Management still calls IdpPluginClient::provision_tenant and deprovision_tenant; provider implementations may use this trait to decide whether to create resources or complete as a no-op.
    #[serde(default)]
    idp_provisioning: bool,
}

impl TenantTypeTraitsV1 {
    /// Start a builder requiring explicit parent types and provisioning policy.
    ///
    /// Both setters may be called in either order. Empty parents and `false` are
    /// valid explicit choices; schema defaults for JSON-authored declarations
    /// remain unchanged. All trait values are serialized, including defaults.
    ///
    /// Incomplete policy declarations cannot be built:
    ///
    /// ```compile_fail
    /// use account_management_sdk::gts::TenantTypeTraitsV1;
    /// let _ = TenantTypeTraitsV1::builder().build();
    /// ```
    ///
    /// ```compile_fail
    /// use account_management_sdk::gts::TenantTypeTraitsV1;
    /// let _ = TenantTypeTraitsV1::builder()
    ///     .with_allowed_parent_types(Vec::<String>::new())
    ///     .build();
    /// ```
    ///
    /// ```compile_fail
    /// use account_management_sdk::gts::TenantTypeTraitsV1;
    /// let _ = TenantTypeTraitsV1::builder()
    ///     .with_idp_provisioning(false)
    ///     .build();
    /// ```
    #[must_use]
    pub const fn builder() -> TenantTypeTraitsV1Builder {
        TenantTypeTraitsV1Builder {
            allowed_parent_types: (),
            idp_provisioning: (),
        }
    }
}

/// Builds [`TenantTypeTraitsV1`] after both policy setters have been called.
///
/// Each type parameter holds its value or `()` while the choice is missing.
pub struct TenantTypeTraitsV1Builder<P = (), I = ()> {
    allowed_parent_types: P,
    idp_provisioning: I,
}

impl<P, I> TenantTypeTraitsV1Builder<P, I> {
    /// Set allowed parent type IDs (required); an empty list allows no parents.
    ///
    /// Values are preserved verbatim. Registry admission validates their GTS
    /// identifiers and tenant-type ancestry.
    #[must_use]
    pub fn with_allowed_parent_types(
        self,
        types: impl IntoIterator<Item = impl Into<String>>,
    ) -> TenantTypeTraitsV1Builder<Vec<TenantTypeRef>, I> {
        TenantTypeTraitsV1Builder {
            allowed_parent_types: types
                .into_iter()
                .map(|id| TenantTypeRef(id.into()))
                .collect(),
            idp_provisioning: self.idp_provisioning,
        }
    }

    /// Set the provisioning policy explicitly, including when it is `false`.
    #[must_use]
    pub fn with_idp_provisioning(
        self,
        idp_provisioning: bool,
    ) -> TenantTypeTraitsV1Builder<P, bool> {
        TenantTypeTraitsV1Builder {
            allowed_parent_types: self.allowed_parent_types,
            idp_provisioning,
        }
    }
}

impl TenantTypeTraitsV1Builder<Vec<TenantTypeRef>, bool> {
    /// Build the traits once both policy choices have been supplied.
    #[must_use]
    pub fn build(self) -> TenantTypeTraitsV1 {
        TenantTypeTraitsV1 {
            allowed_parent_types: self.allowed_parent_types,
            idp_provisioning: self.idp_provisioning,
        }
    }
}

/// Base tenant-type envelope (abstract): closed root, open `payload` container
/// (GTS spec §4.4.1). Derived types describe their content in `payload`; a root
/// with no container made them either non-composing or unable to carry data.
///
/// `required` is stated explicitly because schemars would derive it from field
/// optionality and list `id` too — and `id` is inert, present only to satisfy the
/// macro's base-struct contract, which rejects `Option<GtsInstanceId>`.
#[gts_type_schema(
    dir_path = "schemas",
    base = true,
    type_id = gts_id!("cf.core.am.tenant_type.v1~"),
    description = "Base tenant type schema for Account Management. Derived tenant type schemas resolve behavioral traits via x-gts-traits. Traits configure system behavior for processing tenants of each type - they are not part of the tenant instance data model.",
    properties = "id,payload",
    traits_schema = inline(TenantTypeTraitsV1),
    // Inline-only `x-gts-traits` defaults (not in docs/schemas). gts's
    // OP#13 `validate_entity_traits` rejects an `x-gts-traits-schema` with
    // no values in the chain — even for abstract types — so the abstract
    // base MUST carry defaults or types-registry ready-commit fails and the
    // server cannot boot. Mirrors the trait-schema `default`s; guarded by
    // `sync_tests::tenant_type_envelope_trait_contract_matches_docs`.
    traits = TenantTypeTraitsV1::builder()
        .with_allowed_parent_types(Vec::<String>::new())
        .with_idp_provisioning(false)
        .build(),
    gts_abstract = true
)]
#[schemars(extend("required" = ["payload"]))]
pub struct TenantTypeV1<P> {
    /// Inert: present only to satisfy the gts-macros base-struct contract. Not required.
    pub id: gts::GtsInstanceId,
    /// The open container (§4.4.1). Generic like `BaseEventV1<P>` in
    /// `gts-macros-cli`: a derived Rust struct declared `base = TenantTypeV1`
    /// is substituted here and the chain type-checks end to end. The emitted schema
    /// is `{"type": "object"}` whatever `P` is, so JSON-authored derived types
    /// compose against it too.
    pub payload: P,
}

// ---------------------------------------------------------------------------
// tenant_metadata.v1~ envelope
// ---------------------------------------------------------------------------

// How `MetadataService` resolves a metadata schema's values across the
// tenant hierarchy. Serialises snake_case to match the wire tokens read
// by `metadata_schema_registry`. NOTE: variant `///` docs would make
// schemars emit a `oneOf` of `const` subschemas instead of the flat
// `enum: ["override_only", "inherit"]` the documented contract uses, so
// the variants are left undocumented here.
// Variants exist for schema generation (`enum` values); only `OverrideOnly`
// is constructed in Rust (via `Default`).
#[allow(dead_code)]
#[derive(JsonSchema, serde::Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MetadataInheritancePolicy {
    #[default]
    OverrideOnly,
    Inherit,
}

// Behavioural traits for `gts.cf.core.am.tenant_metadata.v1~` — emitted
// as the envelope's `x-gts-traits-schema` (plain `//`; see
// `TenantTypeTraitsV1`).
#[allow(clippy::doc_markdown)]
#[derive(JsonSchema, serde::Serialize, GtsTraitsSchema)]
#[serde(deny_unknown_fields)]
pub struct TenantMetadataTraits {
    /// How MetadataService resolves values across the tenant hierarchy for this schema, per MetadataInheritancePolicy. 'override_only' (MetadataInheritancePolicy::OverrideOnly) returns the tenant's own entry or empty; 'inherit' (MetadataInheritancePolicy::Inherit) walks ancestors via parent_id, includes the nearest self-managed ancestor, then stops.
    #[serde(default)]
    pub inheritance_policy: MetadataInheritancePolicy,
}

/// Base tenant-metadata envelope (abstract): same shape as
/// [`TenantTypeV1`], and unlike it this one has validated instances — a
/// stored metadata value is checked against its derived schema.
/// `MetadataSchemaRegistry::validate_value` composes the envelope around AM's
/// stored payload, so the REST contract is unchanged.
#[gts_type_schema(
    dir_path = "schemas",
    base = true,
    type_id = gts_id!("cf.core.am.tenant_metadata.v1~"),
    description = "Base tenant metadata schema for Account Management. Derived metadata schemas resolve behavioral traits via x-gts-traits. Traits configure how MetadataService treats entries of each schema - they are not part of the metadata payload.",
    properties = "id,payload",
    traits_schema = inline(TenantMetadataTraits),
    // Inline-only `x-gts-traits` default — see `TenantTypeV1` for
    // the OP#13 rationale. Guarded by
    // `sync_tests::tenant_metadata_envelope_trait_contract_matches_docs`.
    traits = serde_json::json!({ "inheritance_policy": "override_only" }),
    gts_abstract = true
)]
#[schemars(extend("required" = ["payload"]))]
pub struct TenantMetadataEnvelopeV1<P> {
    /// Inert: present only to satisfy the gts-macros base-struct contract. Not required.
    pub id: gts::GtsInstanceId,
    /// The open container (§4.4.1): a metadata value's own fields live here.
    pub payload: P,
}

#[cfg(test)]
mod resource_type_tests {
    use toolkit_gts::all_inventory_type_schemas;

    /// Both PEP resource types AM enforces on but never published must now be
    /// in the link-time type-schema inventory, so RBAC can validate a role's
    /// `target_type` against them (without registration every AM op is 403).
    #[test]
    fn tenant_and_conversion_request_type_schemas_are_registered() {
        let blob = serde_json::to_string(
            &all_inventory_type_schemas().expect("collect inventory type schemas"),
        )
        .expect("serialize inventory type schemas");
        assert!(
            blob.contains(super::TENANT_RESOURCE_TYPE),
            "tenant.v1~ type schema not registered in inventory"
        );
        assert!(
            blob.contains(super::CONVERSION_REQUEST_RESOURCE_TYPE),
            "conversion_request.v1~ type schema not registered in inventory"
        );
        assert!(
            blob.contains(super::SERVICE_ACCOUNT_RESOURCE_TYPE),
            "service_account.v1~ type schema not registered in inventory"
        );
        // The Resource Group container type ends in the same segment, so look
        // for the whole id.
        assert!(
            blob.contains(&format!("gts://{}\"", super::USER_GROUP_RESOURCE_TYPE)),
            "user_group.v1~ type schema not registered in inventory"
        );
        assert!(
            blob.contains(super::USER_GROUP_MEMBERSHIP_RESOURCE_TYPE),
            "user_group_membership.v1~ type schema not registered in inventory"
        );
    }

    /// The generated `TYPE_ID` const is the source-of-truth tie between the
    /// registered schema and the SDK resource-type literal.
    #[test]
    fn registered_type_ids_match_resource_type_consts() {
        use gts::GtsSchema;
        assert_eq!(super::TenantV1::TYPE_ID, super::TENANT_RESOURCE_TYPE);
        assert_eq!(
            super::ConversionRequestV1::TYPE_ID,
            super::CONVERSION_REQUEST_RESOURCE_TYPE
        );
        assert_eq!(
            super::ServiceAccountV1::TYPE_ID,
            super::SERVICE_ACCOUNT_RESOURCE_TYPE
        );
        assert_eq!(super::UserGroupV1::TYPE_ID, super::USER_GROUP_RESOURCE_TYPE);
        assert_eq!(
            super::UserGroupMembershipV1::TYPE_ID,
            super::USER_GROUP_MEMBERSHIP_RESOURCE_TYPE
        );
    }
}

#[cfg(test)]
mod user_schema_constraints_tests {
    //! Drift guard: the macro-generated `UserV1` schema — the one that
    //! reaches the Types Registry at boot — MUST carry the `minLength` / `maxLength` /
    //! `format` constraints documented in `docs/schemas/user.v1.schema.json`.
    //! Until <https://github.com/GlobalTypeSystem/gts-rust/issues/86> was
    //! understood these were silently dropped; schemars field helpers on
    //! `UserV1` now forward them verbatim through `schemars::schema_for!`.

    use serde_json::Value;

    use super::UserV1;

    fn user_schema() -> Value {
        serde_json::from_str(&UserV1::gts_schema_with_refs_as_string())
            .expect("UserV1 schema must be valid JSON")
    }

    /// Property subschema for `field`; panics with the full schema dump
    /// so a structural surprise (e.g. an unexpected `Option` wrapping) is
    /// immediately visible.
    fn property<'a>(schema: &'a Value, field: &str) -> &'a Value {
        schema
            .get("properties")
            .and_then(|p| p.get(field))
            .unwrap_or_else(|| {
                panic!(
                    "property `{field}` missing from UserV1 schema:\n{}",
                    serde_json::to_string_pretty(schema).unwrap()
                )
            })
    }

    /// Look up a constraint keyword on a property, descending into
    /// `anyOf` / `oneOf` / `allOf` branches so `Option<String>` fields
    /// (which schemars may model as a nullable union) are handled.
    fn constraint<'a>(prop: &'a Value, key: &str) -> Option<&'a Value> {
        if let Some(v) = prop.get(key) {
            return Some(v);
        }
        for branch in ["anyOf", "oneOf", "allOf"] {
            if let Some(arr) = prop.get(branch).and_then(Value::as_array) {
                for sub in arr {
                    if let Some(v) = sub.get(key) {
                        return Some(v);
                    }
                }
            }
        }
        None
    }

    #[test]
    fn username_carries_length_bounds() {
        let schema = user_schema();
        let username = property(&schema, "username");
        assert_eq!(
            constraint(username, "minLength").and_then(Value::as_u64),
            Some(1),
            "username minLength missing; schema:\n{}",
            serde_json::to_string_pretty(&schema).unwrap()
        );
        assert_eq!(
            constraint(username, "maxLength").and_then(Value::as_u64),
            Some(255),
            "username maxLength missing; schema:\n{}",
            serde_json::to_string_pretty(&schema).unwrap()
        );
    }

    #[test]
    fn email_carries_email_format() {
        let schema = user_schema();
        let email = property(&schema, "email");
        assert_eq!(
            constraint(email, "format").and_then(Value::as_str),
            Some("email"),
            "email `format: email` missing; schema:\n{}",
            serde_json::to_string_pretty(&schema).unwrap()
        );
    }

    #[test]
    fn optional_profile_fields_carry_length_bounds() {
        let schema = user_schema();
        for field in ["display_name", "first_name", "last_name"] {
            let prop = property(&schema, field);
            assert_eq!(
                constraint(prop, "minLength").and_then(Value::as_u64),
                Some(1),
                "{field} minLength missing; schema:\n{}",
                serde_json::to_string_pretty(&schema).unwrap()
            );
            assert_eq!(
                constraint(prop, "maxLength").and_then(Value::as_u64),
                Some(255),
                "{field} maxLength missing; schema:\n{}",
                serde_json::to_string_pretty(&schema).unwrap()
            );
        }
    }
}

#[cfg(test)]
mod tenant_schema_constraints_tests {
    //! Drift guard: the published Tenant v1 resource keeps its existing name
    //! bounds, shared with fixed command validation through SDK constants.

    use serde_json::Value;

    use super::TenantV1;

    #[test]
    fn tenant_schema_declares_name_with_length_bounds() {
        let schema: Value = serde_json::from_str(&TenantV1::gts_schema_with_refs_as_string())
            .expect("TenantV1 schema must be valid JSON");
        let name = schema
            .get("properties")
            .and_then(|p| p.get("name"))
            .unwrap_or_else(|| {
                panic!(
                    "TenantV1 schema missing `name` property:\n{}",
                    serde_json::to_string_pretty(&schema).unwrap()
                )
            });
        assert_eq!(
            name.get("minLength").and_then(Value::as_u64),
            Some(1),
            "tenant name minLength missing; schema:\n{}",
            serde_json::to_string_pretty(&schema).unwrap()
        );
        assert_eq!(
            name.get("maxLength").and_then(Value::as_u64),
            Some(255),
            "tenant name maxLength missing; schema:\n{}",
            serde_json::to_string_pretty(&schema).unwrap()
        );
    }
}

#[cfg(test)]
mod sync_tests {
    //! Drift guard: the macro-generated envelope's root data shape and trait
    //! contract MUST agree with `docs/schemas/<name>.v1.schema.json`. Runtime-only
    //! trait defaults are asserted separately because the published schemas do
    //! not carry `x-gts-traits`.

    use std::fs;
    use std::path::PathBuf;

    use gts::schema_traits::X_GTS_TRAITS_SCHEMA;
    use gts::{GtsSchema, X_GTS_TYPE_REF};
    use serde_json::Value;

    use super::{TenantMetadataEnvelopeV1, TenantTypeV1};

    fn read_disk_schema(file_name: &str) -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("docs")
            .join("schemas")
            .join(file_name);
        let body = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        serde_json::from_str(&body)
            .unwrap_or_else(|err| panic!("parse {} as JSON: {err}", path.display()))
    }

    /// Assert the macro-generated `x-gts-traits-schema` equals the
    /// documented one, that the envelope is marked abstract, and that it
    /// declares the `x-gts-traits` **default values** required for gts's
    /// OP#13 entity-trait completeness check.
    ///
    /// `gts::store::validate_entity_traits` (run for every schema at
    /// types-registry ready-commit) rejects any chain that declares an
    /// `x-gts-traits-schema` without supplying matching `x-gts-traits`
    /// values — and, unlike `validate_schema_traits`, it does NOT exempt
    /// abstract types. So the abstract base MUST still carry default trait
    /// values or the whole types-registry post-init fails (server cannot
    /// boot). These defaults are inline-only — they are intentionally not
    /// part of `docs/schemas/*.json`, matching the pre-macro envelope
    /// registration — so they are asserted separately from the disk diff.
    fn assert_trait_contract(
        generated: &Value,
        disk: &Value,
        type_id: &str,
        expected_traits: &Value,
    ) {
        assert_eq!(
            generated.get("x-gts-traits-schema"),
            disk.get("x-gts-traits-schema"),
            "macro x-gts-traits-schema for {type_id} drifted from docs/schemas/ -- \
             re-sync the trait struct with the documented trait contract",
        );
        assert_eq!(
            generated.get("x-gts-abstract"),
            Some(&Value::Bool(true)),
            "envelope {type_id} must be x-gts-abstract: true (pure trait carrier)",
        );
        assert_eq!(
            generated.get("x-gts-abstract"),
            disk.get("x-gts-abstract"),
            "envelope {type_id} x-gts-abstract drifted from docs/schemas/",
        );
        assert_eq!(
            generated.get("x-gts-traits"),
            Some(expected_traits),
            "envelope {type_id} must declare x-gts-traits default values to satisfy gts \
             OP#13 (validate_entity_traits rejects an x-gts-traits-schema with no values \
             in the chain, even for abstract types). These defaults were dropped in the \
             gts-0.10.0 macro migration; restore them via the macro `traits = ...` param.",
        );
    }

    /// Assert the closed envelope and designated open payload container stay in
    /// sync with the published schema, without coupling descriptive metadata or
    /// JSON object key ordering to this test.
    fn assert_data_shape(generated: &Value, disk: &Value, type_id: &str) {
        for field in ["additionalProperties", "properties", "required"] {
            assert_eq!(
                generated.get(field),
                disk.get(field),
                "macro root field `{field}` for {type_id} drifted from docs/schemas/",
            );
        }
    }

    #[test]
    fn tenant_type_envelope_trait_contract_matches_docs() {
        // `()` is the empty container: this asserts the *envelope's* contract, which
        // is the same whatever a derived type puts in the slot.
        let generated = TenantTypeV1::<()>::gts_schema_with_refs();
        let disk = read_disk_schema("tenant_type.v1.schema.json");
        assert_trait_contract(
            &generated,
            &disk,
            TenantTypeV1::<()>::TYPE_ID,
            &serde_json::json!({ "allowed_parent_types": [], "idp_provisioning": false }),
        );
        assert_data_shape(&generated, &disk, TenantTypeV1::<()>::TYPE_ID);
        // `type_id` and the `allowed_parent_types` `x-gts-type-ref` are separate
        // attribute literals (Rust attributes can't reference a const), so
        // guard that they agree: the ref must equal this envelope's TYPE_ID
        // so derived chains validate against the correct base prefix.
        let xref = generated.pointer(&format!(
            "/{X_GTS_TRAITS_SCHEMA}/properties/allowed_parent_types/items/{X_GTS_TYPE_REF}"
        ));
        assert_eq!(
            xref.and_then(Value::as_str),
            Some(TenantTypeV1::<()>::TYPE_ID),
            "allowed_parent_types x-gts-type-ref literal must match the envelope's type_id literal",
        );
    }

    #[test]
    fn tenant_metadata_envelope_trait_contract_matches_docs() {
        let generated = TenantMetadataEnvelopeV1::<()>::gts_schema_with_refs();
        let disk = read_disk_schema("tenant_metadata.v1.schema.json");
        assert_trait_contract(
            &generated,
            &disk,
            TenantMetadataEnvelopeV1::<()>::TYPE_ID,
            &serde_json::json!({ "inheritance_policy": "override_only" }),
        );
        assert_data_shape(&generated, &disk, TenantMetadataEnvelopeV1::<()>::TYPE_ID);
    }
}

#[cfg(test)]
mod tenant_type_traits_tests {
    //! The builder requires explicit policy choices and preserves the wire contract.

    use super::TenantTypeTraitsV1;
    use toolkit_gts::gts_id;

    #[test]
    fn explicit_root_policy_serializes_empty_parents_and_false() {
        let traits = TenantTypeTraitsV1::builder()
            .with_allowed_parent_types(Vec::<String>::new())
            .with_idp_provisioning(false)
            .build();
        assert_eq!(
            serde_json::to_value(traits).expect("traits"),
            serde_json::json!({"allowed_parent_types": [], "idp_provisioning": false})
        );
    }

    #[test]
    fn both_setter_orders_preserve_parent_ids_and_provisioning_policy() {
        let parent = gts_id!("cf.core.am.tenant_type.v1~example.core.am.parent.v1~");
        let parents_first = TenantTypeTraitsV1::builder()
            .with_allowed_parent_types([parent])
            .with_idp_provisioning(true)
            .build();
        let provisioning_first = TenantTypeTraitsV1::builder()
            .with_idp_provisioning(true)
            .with_allowed_parent_types(vec![parent.to_owned()])
            .build();
        for traits in [parents_first, provisioning_first] {
            assert_eq!(
                serde_json::to_value(traits).expect("traits"),
                serde_json::json!({"allowed_parent_types": [parent], "idp_provisioning": true})
            );
        }
    }
}
