//! The configuration as the gear loads it: the deserialized form, built from
//! the JSON value the toolkit hands every gear (`toolkit::config`), then
//! validated into [`Config`]. Secrets are literal here; the gear expands
//! `${VAR}` references before validation.

use std::path::PathBuf;

use secrecy::ExposeSecret;
use serde_json::json;
use url::Url;
use uuid::{Uuid, uuid};

use super::{Config, ConfigError, ConfigFile, Role, WorkerTenant, WorkerTokenIssuer};

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");

/// The worker configuration of `reports.yaml`, with literal secrets.
fn worker_configuration() -> serde_json::Value {
    json!({
        "role": "worker",
        "broker_url": "http://expense-broker:8081",
        "worker_tenants": [
            {
                "tenant_id": "a0000000-0000-4000-8000-000000000001",
                "client_id": "reports-worker-a",
                "client_secret": "secret-a"
            },
            {
                "tenant_id": "b0000000-0000-4000-8000-000000000002",
                "client_id": "reports-worker-b",
                "client_secret": "secret-b"
            }
        ],
        "worker_token_issuer": {
            "url": "https://keycloak:8443/realms/expense-reports",
            "ca_certificate_paths": ["/app/certs/ca.pem"]
        }
    })
}

/// Deserializes `value` as the gear does and validates it; a value that does
/// not deserialize fails the test at the caller's line.
#[track_caller]
fn load(value: serde_json::Value) -> Result<Config, ConfigError> {
    let file: ConfigFile = serde_json::from_value(value).expect("the configuration deserializes");
    Config::try_from(file)
}

/// The refusal `value` is loaded with, and its text. A configuration that
/// loads fails the test at the caller's line.
#[track_caller]
fn refusal(value: serde_json::Value) -> (ConfigError, String) {
    let loaded = load(value);
    let Err(error) = loaded else {
        panic!("the configuration must be refused, loaded: {loaded:?}");
    };
    let text = error.to_string();
    (error, text)
}

#[test]
fn a_worker_configuration_loads_with_its_tenants_and_issuer() {
    let config = load(worker_configuration()).expect("the configuration loads");

    let Config {
        role,
        broker_url,
        worker_tenants,
        worker_token_issuer,
    } = config;
    assert_eq!(role, Role::Worker);
    assert_eq!(
        broker_url,
        Url::parse("http://expense-broker:8081").expect("a URL")
    );
    let [tenant_a, tenant_b] = worker_tenants.as_slice() else {
        panic!("two worker tenants: {worker_tenants:?}");
    };
    let WorkerTenant {
        tenant_id,
        client_id,
        client_secret,
    } = tenant_a;
    assert_eq!(
        (
            *tenant_id,
            client_id.as_str(),
            client_secret.expose_secret()
        ),
        (TENANT_A, "reports-worker-a", "secret-a")
    );
    let WorkerTenant {
        tenant_id,
        client_id,
        client_secret,
    } = tenant_b;
    assert_eq!(
        (
            *tenant_id,
            client_id.as_str(),
            client_secret.expose_secret()
        ),
        (TENANT_B, "reports-worker-b", "secret-b")
    );
    assert_eq!(
        worker_token_issuer,
        WorkerTokenIssuer {
            url: Url::parse("https://keycloak:8443/realms/expense-reports").expect("a URL"),
            ca_certificate_paths: vec![PathBuf::from("/app/certs/ca.pem")],
        }
    );
}

#[test]
fn a_nil_worker_tenant_is_refused_naming_its_entry() {
    let mut value = worker_configuration();
    value["worker_tenants"][1]["tenant_id"] = json!("00000000-0000-0000-0000-000000000000");

    assert_eq!(
        refusal(value),
        (
            ConfigError::NilTenant { index: 1 },
            "worker_tenants[1].tenant_id is the nil UUID, which names no tenant".to_owned()
        )
    );
}

#[test]
fn a_duplicate_worker_tenant_is_refused() {
    let mut value = worker_configuration();
    value["worker_tenants"][1]["tenant_id"] = json!("a0000000-0000-4000-8000-000000000001");

    assert_eq!(
        refusal(value),
        (
            ConfigError::DuplicateTenant { index: 1, first: 0 },
            "worker_tenants[1].tenant_id repeats worker_tenants[0].tenant_id: a tenant has one entry"
                .to_owned()
        )
    );
}

#[test]
fn a_blank_client_id_is_refused() {
    let mut value = worker_configuration();
    value["worker_tenants"][0]["client_id"] = json!("  ");

    assert_eq!(
        refusal(value),
        (
            ConfigError::BlankClientId { index: 0 },
            "worker_tenants[0].client_id is blank: the token issuer needs a client id".to_owned()
        )
    );
}

#[test]
fn an_empty_client_secret_is_refused() {
    let mut value = worker_configuration();
    value["worker_tenants"][1]["client_secret"] = json!("");

    assert_eq!(
        refusal(value),
        (
            ConfigError::EmptyClientSecret { index: 1 },
            "worker_tenants[1].client_secret is empty".to_owned()
        )
    );
}

/// `${1A}` names no variable the expansion recognises, so expansion leaves it
/// as written.
#[test]
fn an_unrecognised_reference_left_in_a_client_secret_is_refused() {
    let mut value = worker_configuration();
    value["worker_tenants"][0]["client_secret"] = json!("${1A}");

    assert_eq!(
        refusal(value),
        (
            ConfigError::UnresolvedClientSecret { index: 0 },
            "worker_tenants[0].client_secret is refused: it holds `${` after expansion, from a \
             reference the expansion does not recognise (such as `${1A}`) or from the secret \
             value itself"
                .to_owned()
        )
    );
}

/// `ab${cd` stands for a secret whose own value holds `${`: expansion runs in
/// one pass and leaves an expanded value as it is.
#[test]
fn a_client_secret_value_holding_dollar_brace_is_refused() {
    let mut value = worker_configuration();
    value["worker_tenants"][1]["client_secret"] = json!("ab${cd");

    assert_eq!(
        refusal(value),
        (
            ConfigError::UnresolvedClientSecret { index: 1 },
            "worker_tenants[1].client_secret is refused: it holds `${` after expansion, from a \
             reference the expansion does not recognise (such as `${1A}`) or from the secret \
             value itself"
                .to_owned()
        )
    );
}

#[test]
fn an_http_token_issuer_is_refused() {
    let mut value = worker_configuration();
    value["worker_token_issuer"]["url"] = json!("http://keycloak:8080/realms/expense-reports");

    assert_eq!(
        refusal(value),
        (
            ConfigError::InsecureTokenIssuer,
            "worker_token_issuer.url must be an absolute https URL".to_owned()
        )
    );
}

#[test]
fn a_broker_url_that_is_not_absolute_is_refused() {
    let mut relative = worker_configuration();
    relative["broker_url"] = json!("/events");
    // A host and port without a scheme parses as the scheme `expense-broker`.
    let mut schemeless = worker_configuration();
    schemeless["broker_url"] = json!("expense-broker:8081");

    let expected = (
        ConfigError::InvalidBrokerUrl,
        "broker_url must be an absolute http or https URL".to_owned(),
    );
    assert_eq!(refusal(relative), expected);
    assert_eq!(refusal(schemeless), expected);
}

#[test]
fn an_https_broker_url_loads() {
    let mut value = worker_configuration();
    value["broker_url"] = json!("https://expense-broker:8443");

    let config = load(value).expect("an https broker loads");

    let Config {
        role,
        broker_url,
        worker_tenants,
        worker_token_issuer,
    } = config;
    assert_eq!(role, Role::Worker);
    assert_eq!(
        broker_url,
        Url::parse("https://expense-broker:8443").expect("a URL")
    );
    let [tenant_a, tenant_b] = worker_tenants.as_slice() else {
        panic!("two worker tenants: {worker_tenants:?}");
    };
    let WorkerTenant {
        tenant_id,
        client_id,
        client_secret,
    } = tenant_a;
    assert_eq!(
        (
            *tenant_id,
            client_id.as_str(),
            client_secret.expose_secret()
        ),
        (TENANT_A, "reports-worker-a", "secret-a")
    );
    let WorkerTenant {
        tenant_id,
        client_id,
        client_secret,
    } = tenant_b;
    assert_eq!(
        (
            *tenant_id,
            client_id.as_str(),
            client_secret.expose_secret()
        ),
        (TENANT_B, "reports-worker-b", "secret-b")
    );
    assert_eq!(
        worker_token_issuer,
        WorkerTokenIssuer {
            url: Url::parse("https://keycloak:8443/realms/expense-reports").expect("a URL"),
            ca_certificate_paths: vec![PathBuf::from("/app/certs/ca.pem")],
        }
    );
}

#[test]
fn a_worker_role_without_tenants_is_refused() {
    let mut value = worker_configuration();
    value["worker_tenants"] = json!([]);

    assert_eq!(
        refusal(value),
        (
            ConfigError::NoWorkerTenants,
            "worker_tenants is empty: the worker role needs at least one tenant".to_owned()
        )
    );
}

#[test]
fn the_api_role_loads_without_worker_tenants() {
    let mut value = worker_configuration();
    value["role"] = json!("api");
    value["worker_tenants"] = json!([]);

    let config = load(value).expect("the api role loads without worker tenants");

    let Config {
        role,
        broker_url,
        worker_tenants,
        worker_token_issuer,
    } = config;
    assert_eq!(role, Role::Api);
    assert_eq!(
        broker_url,
        Url::parse("http://expense-broker:8081").expect("a URL")
    );
    let [] = worker_tenants.as_slice() else {
        panic!("no worker tenants: {worker_tenants:?}");
    };
    assert_eq!(
        worker_token_issuer,
        WorkerTokenIssuer {
            url: Url::parse("https://keycloak:8443/realms/expense-reports").expect("a URL"),
            ca_certificate_paths: vec![PathBuf::from("/app/certs/ca.pem")],
        }
    );
}

#[test]
fn the_debug_output_names_no_client_secret() {
    const PLANTED: &str = "planted-secret-4f1c";
    let mut value = worker_configuration();
    value["worker_tenants"][0]["client_secret"] = json!(PLANTED);
    value["worker_tenants"][1]["client_secret"] = json!(PLANTED);

    let config = load(value).expect("the configuration loads");

    let redacted = format!("SecretBox<{}>([REDACTED])", std::any::type_name::<str>());
    assert_eq!(
        format!("{:?}", config.worker_tenants()),
        format!(
            "[WorkerTenant {{ tenant_id: {TENANT_A}, client_id: \"reports-worker-a\", \
             client_secret: {redacted} }}, WorkerTenant {{ tenant_id: {TENANT_B}, \
             client_id: \"reports-worker-b\", client_secret: {redacted} }}]"
        )
    );
    let whole = format!("{config:?}");
    assert!(!whole.contains(PLANTED), "{whole}");
    assert!(whole.contains("reports-worker-a"), "{whole}");
}
