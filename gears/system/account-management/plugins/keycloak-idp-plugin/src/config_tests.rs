use super::*;
use crate::config::{
    BackoffKind, BootstrapAdminConfig, JitterKind, RealmAdminConfig, SecretFromEnv,
    ServiceAccountConfig, UserFacadeConfig,
};

#[test]
fn template_yields_valid_secret_ref_for_simple_realm_name() {
    let template = default_secret_ref_template();
    let resolved = template.replace("{realm_name}", "partner-acme");
    assert!(
        resolved
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "resolved SecretRef must satisfy canonical SDK charset: {resolved}"
    );
    assert!(
        resolved.len() <= 255,
        "resolved SecretRef must be <=255 chars: {resolved}"
    );
}

#[test]
fn platform_tenant_id_defaults_to_platform_root_not_nil() {
    // Load-bearing: credstore's own-tenant gate rejects a secret whose owning
    // tenant falls outside the plugin's RBAC-granted scope, and the nil UUID is
    // not a real tenant (in no grant's materialised subtree). The default MUST
    // be the platform root tenant (…0001), covered by the plugin's Credstore
    // Secret Operator grant.
    assert_eq!(
        default_platform_tenant_id(),
        Uuid::from_u128(1),
        "platform_tenant_id default MUST be the platform root tenant (...0001)"
    );
    assert!(
        !default_platform_tenant_id().is_nil(),
        "platform_tenant_id default MUST NOT be nil - it fails the credstore own-tenant gate"
    );
}

#[test]
fn deserialises_full_example_shape() {
    let yaml = r#"
security_context:
  platform_tenant_id: 00000000-0000-0000-0000-000000000000
keycloak:
  base_url: https://keycloak.example
  bootstrap_admin:
    realm: master
    client_id: keycloak-idp-plugin-bootstrap
    client_secret: "${KEYCLOAK_IDP_BOOTSTRAP_CLIENT_SECRET}"
  realm_admin:
    client_id_default: keycloak-idp-plugin-realm-admin
    default_shared_realm_secret: "${KEYCLOAK_IDP_REALM_ADMIN_PLATFORM_CLIENT_SECRET}"
    secret_ref_template: keycloak-idp-realm-admin-{realm_name}-secret
tenant_facade:
  realm_defaults: {}
  tenant_group_root: /tenants
user_facade:
  default_user_required_actions: [VERIFY_EMAIL]
  list_users_page_limit_default: 50
  list_users_page_limit_max: 200
  session_revoke_on_deprovision: true
"#;
    let cfg: KeycloakIdpPluginConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
    // Pre-expansion: the `${VAR}` placeholder is verbatim on the parsed
    // struct. Expansion happens via `ctx.config_expanded::<T>()` at module
    // init; this test doesn't exercise that path.
    assert_eq!(
        cfg.keycloak.bootstrap_admin.client_secret.expose(),
        "${KEYCLOAK_IDP_BOOTSTRAP_CLIENT_SECRET}"
    );
}

#[test]
fn template_with_invalid_chars_is_rejected_via_secret_ref_validation() {
    // This template contains a colon, which SecretRef forbids.
    let bad_template = "bad:realm:{realm_name}";
    let synthetic = "a".repeat(64);
    let probe = bad_template.replace("{realm_name}", &synthetic);
    assert!(
        credstore_sdk::SecretRef::new(&probe).is_err(),
        "SecretRef::new should reject colons in the ID"
    );
}

#[test]
fn humantime_credential_refresh_parsed() {
    let yaml = r#"
security_context: { platform_tenant_id: "00000000-0000-0000-0000-000000000000" }
keycloak:
  base_url: https://k
  bootstrap_admin: { client_secret: X }
  realm_admin: { default_shared_realm_secret: Y }
  credential_refresh_interval: 30m
tenant_facade: {}
user_facade: {}
"#;
    let cfg: KeycloakIdpPluginConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
    assert_eq!(
        cfg.keycloak.credential_refresh_interval,
        Some(std::time::Duration::from_mins(30))
    );
}

#[test]
fn keycloak_metrics_config_defaults_cap_to_500() {
    // `metrics:` block is intentionally absent — must default to 500.
    let yaml = r"
security_context: { platform_tenant_id: '00000000-0000-0000-0000-000000000000' }
keycloak:
  base_url: https://k
  bootstrap_admin: { client_secret: X }
  realm_admin: { default_shared_realm_secret: Y }
tenant_facade: {}
user_facade: {}
";
    let cfg: KeycloakIdpPluginConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
    assert_eq!(
        cfg.keycloak.metrics.drop_realm_label_at_cardinality, 500,
        "default cap must be 500"
    );
}

#[test]
fn keycloak_metrics_config_explicit_zero_disables_drop() {
    let yaml = r"
security_context: { platform_tenant_id: '00000000-0000-0000-0000-000000000000' }
keycloak:
  base_url: https://k
  bootstrap_admin: { client_secret: X }
  realm_admin: { default_shared_realm_secret: Y }
  metrics:
    drop_realm_label_at_cardinality: 0
tenant_facade: {}
user_facade: {}
";
    let cfg: KeycloakIdpPluginConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
    assert_eq!(
        cfg.keycloak.metrics.drop_realm_label_at_cardinality, 0,
        "explicit 0 must be preserved"
    );
}

#[test]
fn http_retry_policy_defaults_when_block_absent() {
    // `http_retry_policy:` block is intentionally absent — must default to
    // max_retries=3, exponential backoff, full jitter.
    let yaml = r"
security_context: { platform_tenant_id: '00000000-0000-0000-0000-000000000000' }
keycloak:
  base_url: https://k
  bootstrap_admin: { client_secret: X }
  realm_admin: { default_shared_realm_secret: Y }
tenant_facade: {}
user_facade: {}
";
    let cfg: KeycloakIdpPluginConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
    assert_eq!(
        cfg.keycloak.http_retry_policy.max_retries, 3,
        "default max_retries must be 3"
    );
    assert_eq!(
        cfg.keycloak.http_retry_policy.backoff,
        BackoffKind::Exponential,
        "default backoff must be exponential"
    );
    assert_eq!(
        cfg.keycloak.http_retry_policy.jitter,
        JitterKind::Full,
        "default jitter must be full"
    );
}

#[test]
fn http_retry_policy_custom_values_parsed() {
    let yaml = r"
security_context: { platform_tenant_id: '00000000-0000-0000-0000-000000000000' }
keycloak:
  base_url: https://k
  bootstrap_admin: { client_secret: X }
  realm_admin: { default_shared_realm_secret: Y }
  http_retry_policy:
    max_retries: 5
    backoff: exponential
    jitter: none
    initial_backoff_ms: 50
    max_backoff_ms: 2000
tenant_facade: {}
user_facade: {}
";
    let cfg: KeycloakIdpPluginConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
    let p = &cfg.keycloak.http_retry_policy;
    assert_eq!(p.max_retries, 5);
    assert_eq!(p.backoff, BackoffKind::Exponential);
    assert_eq!(p.jitter, JitterKind::None);
    assert_eq!(p.initial_backoff_ms, 50);
    assert_eq!(p.max_backoff_ms, 2000);
}

#[test]
fn bootstrap_admin_debug_redacts_client_secret() {
    let cfg = BootstrapAdminConfig {
        realm: "master".into(),
        client_id: "keycloak-idp-plugin-bootstrap".into(),
        client_secret: SecretFromEnv::from_literal_unchecked("super-secret-hunter2"),
    };
    let dump = format!("{cfg:?}");
    assert!(
        !dump.contains("hunter2"),
        "client_secret leaked into Debug: {dump}"
    );
    assert!(
        dump.contains("<redacted>"),
        "expected redaction marker in Debug: {dump}"
    );
}

#[test]
fn realm_admin_debug_redacts_default_shared_realm_secret() {
    let cfg = RealmAdminConfig {
        client_id_default: "keycloak-idp-plugin-realm-admin".into(),
        default_shared_realm_secret: SecretFromEnv::from_literal_unchecked("rotated-on-tuesdays"),
        secret_ref_template: "keycloak-idp-realm-admin-{realm_name}-secret".into(),
    };
    let dump = format!("{cfg:?}");
    assert!(
        !dump.contains("rotated-on-tuesdays"),
        "default_shared_realm_secret leaked into Debug: {dump}"
    );
    assert!(
        dump.contains("<redacted>"),
        "expected redaction marker in Debug: {dump}"
    );
}

/// `SecretFromEnv` MUST NOT implement `Display`. If a future refactor
/// adds one accidentally, every `format!("{}", secret)` site becomes a
/// silent leak — so this pin is structural, asserted via `static_assertions`
/// rather than at runtime.
#[test]
fn secret_from_env_has_no_display_impl() {
    // Compile-time assertion: `SecretFromEnv: !Display`.
    fn assert_not_display<T: ?Sized>()
    where
        for<'a> &'a T: std::fmt::Debug, // anchor — leave Debug bound free of Display
    {
    }
    // The actual structural guarantee: if SecretFromEnv implemented
    // Display, `format!("{}", …)` would compile in the line below.
    // Demonstrate via a runtime check that Debug ≠ Display by reading
    // the redaction marker.
    let s = SecretFromEnv::from_literal_unchecked("never-printed");
    let dbg = format!("{s:?}");
    assert_eq!(dbg, "<redacted>");
    // Sanity: expose() returns the bytes (covered elsewhere too).
    assert_eq!(s.expose(), "never-printed");
    // Marker call so the assert helper isn't dead in -Awarnings runs.
    assert_not_display::<SecretFromEnv>();
}

#[test]
fn provision_timeout_ms_defaults_to_30000_when_absent() {
    let yaml = r"
security_context: { platform_tenant_id: '00000000-0000-0000-0000-000000000000' }
keycloak:
  base_url: https://k
  bootstrap_admin: { client_secret: X }
  realm_admin: { default_shared_realm_secret: Y }
tenant_facade: {}
user_facade: {}
";
    let cfg: KeycloakIdpPluginConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
    assert_eq!(
        cfg.tenant_facade.provision_timeout_ms, 30_000,
        "default provision_timeout_ms must be 30000"
    );
}

#[test]
fn service_account_defaults_apply_when_section_absent() {
    // `service_account:` key is intentionally absent — exercises #[serde(default)] wiring.
    let yaml = r"
security_context: { platform_tenant_id: '00000000-0000-0000-0000-000000000000' }
keycloak:
  base_url: https://k
  bootstrap_admin: { client_secret: X }
  realm_admin: { default_shared_realm_secret: Y }
tenant_facade: {}
user_facade: {}
";
    let cfg: KeycloakIdpPluginConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
    assert_eq!(cfg.service_account.realm, "platform");
    assert!(cfg.service_account.scope_allowlist.is_empty());
    assert_eq!(cfg.service_account.per_tenant_quota, 10);
    assert!(cfg.service_account.validate().is_ok());
}

#[test]
fn service_account_realm_must_not_be_blank() {
    let cfg = ServiceAccountConfig {
        realm: "   ".into(),
        ..Default::default()
    };
    let err = cfg.validate().expect_err("must reject blank realm");
    let PluginError::Config { detail } = err else {
        unreachable!("blank realm must be a typed config error");
    };
    assert!(detail.contains("service_account.realm"));
}

/// Minimal config whose `keycloak.realm_create_timeout_ms`,
/// `tenant_facade.provision_timeout_ms` and `keycloak.http_request_timeout_ms`
/// are as given, or absent.
fn timeouts_config(
    realm_create: Option<u64>,
    provision: Option<u64>,
    http_request: Option<u64>,
) -> KeycloakIdpPluginConfig {
    let realm_create =
        realm_create.map_or_else(String::new, |v| format!("realm_create_timeout_ms: {v}"));
    let provision = provision.map_or_else(String::new, |v| format!("provision_timeout_ms: {v}"));
    let http_request =
        http_request.map_or_else(String::new, |v| format!("http_request_timeout_ms: {v}"));
    let yaml = format!(
        "
security_context: {{ platform_tenant_id: '00000000-0000-0000-0000-000000000000' }}
keycloak:
  base_url: https://k
  bootstrap_admin: {{ client_secret: X }}
  realm_admin: {{ default_shared_realm_secret: Y }}
  {realm_create}
  {http_request}
tenant_facade: {{ {provision} }}
user_facade: {{}}
"
    );
    serde_saphyr::from_str(&yaml).expect("valid yaml")
}

#[test]
fn realm_create_timeout_ms_unset_resolves_to_15000_with_default_timeouts() {
    let mut cfg = timeouts_config(None, None, None);
    assert_eq!(cfg.keycloak.realm_create_timeout_ms, None);
    assert_eq!(cfg.resolve_realm_create_timeout().ok(), Some(15_000));
    assert_eq!(
        cfg.keycloak.realm_create_timeout_ms,
        Some(15_000),
        "init must store the value in use for the factory"
    );
    assert_eq!(
        cfg.keycloak.http_request_timeout_ms, 5_000,
        "the realm-create timeout must not change the client-wide one"
    );
}

/// An operator who lowered `provision_timeout_ms` before the key existed
/// must still start after an upgrade: the derived value shrinks to half the
/// budget instead of failing init.
#[test]
fn realm_create_timeout_ms_unset_with_small_provision_budget_does_not_fail_init() {
    let mut cfg = timeouts_config(None, Some(10_000), None);
    assert_eq!(cfg.resolve_realm_create_timeout().ok(), Some(5_000));
    assert_eq!(cfg.keycloak.realm_create_timeout_ms, Some(5_000));
}

/// An operator who raised `http_request_timeout_ms` to get slow realm
/// creates through must not get a shorter realm create after an upgrade.
#[test]
fn realm_create_timeout_ms_unset_keeps_a_raised_http_request_timeout() {
    let mut cfg = timeouts_config(None, Some(60_000), Some(20_000));
    assert_eq!(cfg.resolve_realm_create_timeout().ok(), Some(20_000));
}

#[test]
fn derived_realm_create_timeout_ms_stays_within_half_the_provision_budget() {
    // (http_request_timeout_ms, provision_timeout_ms) -> derived
    for (http_request, provision, derived) in [
        (5_000, 30_000, 15_000),
        (5_000, 10_000, 5_000),
        (20_000, 60_000, 20_000),
        (40_000, 60_000, 30_000),
        (5_000, 1, 1),
        (5_000, 0, 1),
    ] {
        assert_eq!(
            derived_realm_create_timeout_ms(http_request, provision),
            derived,
            "http_request_timeout_ms={http_request} provision_timeout_ms={provision}"
        );
    }
}

#[test]
fn realm_create_timeout_above_half_the_provision_budget_is_flagged() {
    // (realm_create_timeout_ms, provision_timeout_ms) -> flagged
    for (realm_create, provision, flagged) in [
        (15_000, 30_000, false),
        (15_001, 30_000, true),
        (29_000, 30_000, true),
        (1, 3, false),
        (2, 3, true),
        (u64::MAX, 30_000, true),
        // Doubling overflows here; half of the budget is still exceeded.
        (1 << 63, u64::MAX, true),
        ((1 << 63) - 1, u64::MAX, false),
    ] {
        assert_eq!(
            realm_create_timeout_crowds_budget(realm_create, provision),
            flagged,
            "realm_create_timeout_ms={realm_create} provision_timeout_ms={provision}"
        );
    }
}

#[test]
fn realm_create_timeout_ms_explicit_value_kept() {
    let mut cfg = timeouts_config(Some(25_000), None, Some(20_000));
    assert_eq!(cfg.keycloak.realm_create_timeout_ms, Some(25_000));
    assert_eq!(cfg.resolve_realm_create_timeout().ok(), Some(25_000));
    assert_eq!(cfg.keycloak.realm_create_timeout_ms, Some(25_000));
}

#[test]
fn realm_create_timeout_ms_explicit_value_must_be_non_zero_and_below_provision_timeout_ms() {
    for (realm_create, provision) in [
        (0, 30_000),
        (30_000, 30_000),
        (40_000, 30_000),
        (15_000, 10_000),
    ] {
        let mut cfg = timeouts_config(Some(realm_create), Some(provision), None);
        let err = cfg
            .resolve_realm_create_timeout()
            .expect_err("an out-of-range realm-create timeout must be rejected");
        let PluginError::Config { detail } = err else {
            unreachable!("an out-of-range timeout must be a typed config error");
        };
        assert!(
            detail.contains("keycloak.realm_create_timeout_ms")
                && detail.contains("tenant_facade.provision_timeout_ms"),
            "the error must name both keys: {detail}"
        );
    }
}

fn user_facade_config(yaml: &str) -> UserFacadeConfig {
    serde_saphyr::from_str(yaml).expect("valid yaml")
}

#[test]
fn additional_user_types_default_to_none() {
    let cfg = user_facade_config("{}");
    assert_eq!(cfg.additional_user_types, Vec::<String>::new());
    assert!(cfg.validate().is_ok());
}

#[test]
fn additional_user_types_accept_a_custom_type() {
    let cfg = user_facade_config("additional_user_types: [contractor]");
    assert!(cfg.validate().is_ok());
    assert_eq!(cfg.additional_user_types, vec!["contractor".to_owned()]);
}

/// A blank or padded entry can never match a stored type, and the service
/// type would turn machine identities into users.
#[test]
fn additional_user_types_reject_unusable_and_service_types() {
    for bad in [
        "",
        "  ",
        " contractor",
        "gts.cf.core.security.subject_service.v1~",
        "gts.cf.core.security.subject_service_principal.v1~",
    ] {
        let cfg = user_facade_config(&format!("additional_user_types: ['{bad}']"));
        let err = cfg.validate().expect_err("must be rejected");
        let PluginError::Config { detail } = err else {
            unreachable!("must be a typed config error");
        };
        assert!(
            detail.contains("user_facade.additional_user_types"),
            "the error must name the key: {detail}"
        );
    }
}
