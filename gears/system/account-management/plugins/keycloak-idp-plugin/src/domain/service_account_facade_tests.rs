use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use account_management_sdk::idp_service_account::IdpProvisionServiceAccountRequest;
use secrecy::ExposeSecret as _;
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::config::ServiceAccountConfig;
use crate::domain::credstore::CredStoreReader;
use crate::domain::error::{AmbiguousStage, PluginError};
use crate::domain::kc::factory::KeycloakAdminClientFactory;
use crate::domain::kc::transport::KcTransport;
// `purge_tenant_accounts` is a trait method (the tenant-deprovision cascade
// port), so the trait has to be in scope to call it on the concrete facade.
use crate::domain::ports::metrics::{
    FailureMetricsPort, FailureVariant, PluginOp, SaOp, SaOpMetricsPort,
};
use crate::domain::ports::purge::TenantAccountPurgeHook;
use crate::domain::service_account_facade::{ServiceAccountFacade, build_client_id, validate_name};
use crate::domain::system_actor::build_system_ctx;
use crate::domain::test_support::{
    StubCredStore, keycloak_cfg, noop_failure_metrics, noop_sa_metrics,
};
use crate::infra::kc_http::ReqwestKcTransport;

/// Build the resolved tenant context the AM service layer forwards on every
/// service-account call. The facade reads only `tenant_id`; `tenant_name`,
/// `tenant_type`, and the plugin-private `metadata` are present because the
/// contract carries them, not because these tests exercise them.
fn sa_tenant_ctx(tenant_id: Uuid) -> account_management_sdk::IdpTenantContext {
    account_management_sdk::IdpTenantContext::new(
        tenant_id,
        "sa-facade-test",
        gts::GtsTypeId::new(toolkit_gts::gts_id!(
            "cf.core.am.tenant_type.v1~cf.core.am.customer.v1~"
        )),
        None,
    )
}

// -----------------------------------------------------------------------
// Recording metric stubs for emission tests
// -----------------------------------------------------------------------

struct RecordingSpMetrics {
    calls: Mutex<Vec<(SaOp, f64)>>,
}

impl RecordingSpMetrics {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(vec![]),
        })
    }

    fn recorded(&self) -> Vec<(SaOp, f64)> {
        self.calls.lock().clone()
    }
}

impl SaOpMetricsPort for RecordingSpMetrics {
    fn sa_op_duration(&self, op: SaOp, secs: f64) {
        self.calls.lock().push((op, secs));
    }
}

struct RecordingFailureMetrics {
    calls: Mutex<Vec<(PluginOp, String)>>,
}

impl RecordingFailureMetrics {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(vec![]),
        })
    }

    fn recorded(&self) -> Vec<(PluginOp, String)> {
        self.calls.lock().clone()
    }
}

impl FailureMetricsPort for RecordingFailureMetrics {
    fn failure(&self, op: PluginOp, variant: FailureVariant) {
        self.calls.lock().push((op, variant.as_str().to_owned()));
    }
}

fn build_facade_with_metrics(
    server: &MockServer,
    cfg: ServiceAccountConfig,
    sa_metrics: Arc<dyn SaOpMetricsPort>,
    failure_metrics: Arc<dyn FailureMetricsPort>,
) -> ServiceAccountFacade {
    let kc_cfg = keycloak_cfg(&server.uri());
    let cs_reader = CredStoreReader::new(Arc::new(StubCredStore), build_system_ctx(Uuid::nil()));
    let transport: Arc<dyn KcTransport> = Arc::new(ReqwestKcTransport::new(reqwest::Client::new()));
    let factory = Arc::new(KeycloakAdminClientFactory::new(
        kc_cfg,
        transport,
        cs_reader,
        Arc::new(crate::domain::test_support::NoopMetrics),
    ));
    ServiceAccountFacade::new(cfg, factory, sa_metrics, failure_metrics)
}

// -----------------------------------------------------------------------
// Pure-helper tests (Step 1)
// -----------------------------------------------------------------------

#[test]
fn client_id_is_namespaced_by_tenant() {
    let t = Uuid::nil();
    assert_eq!(build_client_id(t, "metrics"), format!("svc-{t}-metrics"));
}

#[test]
fn secret_rep_deserializes_value_into_redacting_wrapper() {
    let rep: super::SecretRep =
        serde_json::from_str(r#"{"value":"must-not-debug"}"#).expect("valid secret response");

    assert_eq!(rep.value.expose_secret(), "must-not-debug");
    assert!(!format!("{:?}", rep.value).contains("must-not-debug"));
}

#[test]
fn name_validation_rejects_bad_input() {
    for bad in ["", "UPPER", "with space", "dot.ted", &"x".repeat(41)] {
        let err = validate_name(bad).expect_err("must reject");
        assert!(
            matches!(err, PluginError::SaInvalidInput { field: Some(ref f), .. } if f == "name")
        );
    }
    assert!(validate_name("metrics-push-1").is_ok());
}

// -----------------------------------------------------------------------
// Wiremock integration tests (Step 5)
// -----------------------------------------------------------------------

const CLIENT_UUID: &str = "11111111-1111-1111-1111-111111111111";
const SA_USER_UUID: &str = "22222222-2222-2222-2222-222222222222";
const SCOPE_UUID: &str = "33333333-3333-3333-3333-333333333333";

fn sa_cfg() -> ServiceAccountConfig {
    ServiceAccountConfig {
        scope_allowlist: vec!["mon:metrics:write".into()],
        ..Default::default()
    }
}

fn build_facade(server: &MockServer, cfg: ServiceAccountConfig) -> ServiceAccountFacade {
    let kc_cfg = keycloak_cfg(&server.uri());
    let cs_reader = CredStoreReader::new(Arc::new(StubCredStore), build_system_ctx(Uuid::nil()));
    let transport: Arc<dyn KcTransport> = Arc::new(ReqwestKcTransport::new(reqwest::Client::new()));
    let factory = Arc::new(KeycloakAdminClientFactory::new(
        kc_cfg,
        transport,
        cs_reader,
        Arc::new(crate::domain::test_support::NoopMetrics),
    ));
    ServiceAccountFacade::new(cfg, factory, noop_sa_metrics(), noop_failure_metrics())
}

/// Rows behind a Keycloak admin search, answered by `first` and `max` the way
/// Keycloak does it: the window is selected first and the rows are loaded
/// afterwards, so a row that is deleted in between is missing from its page.
#[derive(Clone, Default)]
struct Rows(Arc<Mutex<RowsState>>);

#[derive(Default)]
struct RowsState {
    rows: Vec<serde_json::Value>,
    /// Pages answered so far.
    pages: usize,
    /// Rows left out of the page that would hold them.
    left_out: Vec<Uuid>,
    /// Whether left-out rows still count in the next window. Deleted rows do
    /// not.
    still_counted: bool,
    /// A row deleted just before the page with this number is answered.
    deleted_before_page: Option<(usize, Uuid)>,
}

impl Rows {
    fn new(rows: Vec<serde_json::Value>) -> Self {
        let state = RowsState {
            rows,
            ..RowsState::default()
        };
        Self(Arc::new(Mutex::new(state)))
    }

    fn remove(&self, id: &str) -> bool {
        let mut state = self.0.lock();
        let before = state.rows.len();
        state.rows.retain(|row| row["id"] != id);
        state.rows.len() < before
    }

    fn ids(&self) -> Vec<String> {
        let state = self.0.lock();
        state.rows.iter().map(row_id).collect()
    }

    fn pages(&self) -> usize {
        self.0.lock().pages
    }
}

fn row_id(row: &serde_json::Value) -> String {
    row["id"].as_str().expect("row id").to_owned()
}

impl Respond for Rows {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let param = |name: &str| -> Option<usize> {
            let (_, value) = request.url.query_pairs().find(|(key, _)| key == name)?;
            value.parse().ok()
        };
        let (Some(first), Some(max)) = (param("first"), param("max")) else {
            return ResponseTemplate::new(400).set_body_string("no first or max");
        };
        let mut state = self.0.lock();
        state.pages += 1;
        if let Some((page, id)) = state.deleted_before_page
            && page == state.pages
        {
            state.rows.retain(|row| row["id"] != id.to_string());
        }
        let left_out: Vec<String> = state.left_out.iter().map(Uuid::to_string).collect();
        let (gone, page): (Vec<_>, Vec<_>) = state
            .rows
            .iter()
            .skip(first)
            .take(max)
            .cloned()
            .partition(|row| left_out.contains(&row_id(row)));
        if !state.still_counted {
            state.rows.retain(|row| !gone.contains(row));
        }
        ResponseTemplate::new(200).set_body_json(page)
    }
}

/// Mount the client search over `clients` and a delete that takes effect.
async fn mount_clients(server: &MockServer, clients: &Rows) {
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .and(query_param("max", "100"))
        .respond_with(clients.clone())
        .mount(server)
        .await;
    let clients = clients.clone();
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/admin/realms/platform/clients/.+$"))
        .respond_with(move |request: &Request| {
            let id = request.url.path().rsplit('/').next().unwrap_or_default();
            ResponseTemplate::new(if clients.remove(id) { 204 } else { 404 })
        })
        .mount(server)
        .await;
}

async fn mount_bootstrap_token(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/realms/master/protocol/openid-connect/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "t-master",
            "expires_in": 600
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn create_provisions_client_sa_attrs_scope_and_returns_secret() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // quota lookup (search=true) → empty
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    // scopes list (pre-flight, before POST)
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/client-scopes"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"id": SCOPE_UUID, "name": "mon:metrics:write"}])),
        )
        .mount(&server)
        .await;

    // create → 201; assert full confidential SA-only shape + ownership attr
    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .and(body_partial_json(json!({
            "clientId": client_id,
            "publicClient": false,
            "serviceAccountsEnabled": true,
            "standardFlowEnabled": false,
            "directAccessGrantsEnabled": false,
            "implicitFlowEnabled": false,
            "authorizationServicesEnabled": false,
            "clientAuthenticatorType": "client-secret",
            "attributes": { "cf.provisioning.tenant_id": tenant.to_string() },
        })))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;

    // exact lookup → rep
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": CLIENT_UUID}])))
        .mount(&server)
        .await;

    // SA user fetch
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
        })))
        .mount(&server)
        .await;

    // SA attrs PUT — assert tenant_id + user_type attributes
    Mock::given(method("PUT"))
        .and(path(format!("/admin/realms/platform/users/{SA_USER_UUID}")))
        .and(body_partial_json(json!({
            "attributes": {
                "tenant_id": [tenant.to_string()],
                "user_type": ["gts.cf.core.security.subject_service.v1~"],
            }
        })))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    // scope attach (uuid already resolved from pre-flight)
    Mock::given(method("PUT"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/default-client-scopes/{SCOPE_UUID}"
        )))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    // secret read
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "secret", "value": "s3cr3t"})),
        )
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req = IdpProvisionServiceAccountRequest::new(
        sa_tenant_ctx(tenant),
        "metrics".into(),
        vec!["mon:metrics:write".into()],
    );
    let creds = facade
        .create_inner(&ctx, &req)
        .await
        .expect("create must succeed");
    assert_eq!(creds.client_id, client_id);
    assert_eq!(creds.client_secret.expose_secret(), "s3cr3t");
    assert!(
        creds
            .token_url
            .ends_with("/realms/platform/protocol/openid-connect/token")
    );
    assert_eq!(creds.subject_id.to_string(), SA_USER_UUID);
}

#[tokio::test]
async fn create_rejects_scope_outside_allowlist() {
    let server = MockServer::start().await;
    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req = IdpProvisionServiceAccountRequest::new(
        sa_tenant_ctx(Uuid::new_v4()),
        "metrics".into(),
        vec!["admin:everything".into()],
    );
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("must reject");
    assert!(matches!(err, PluginError::SaInvalidInput { field: Some(ref f), .. } if f == "scopes"));
}

#[tokio::test]
async fn create_rejects_when_quota_reached() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let prefix = format!("svc-{tenant}-");
    let existing: Vec<_> = (0..10)
        .map(|i| {
            json!({
                "id": Uuid::new_v4(),
                "clientId": format!("{prefix}sa{i}"),
                "attributes": { "cf.provisioning.tenant_id": [tenant.to_string()] },
            })
        })
        .collect();
    mount_clients(&server, &Rows::new(existing)).await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let err = facade.create_inner(&ctx, &req).await.expect_err("quota");
    assert!(matches!(err, PluginError::SaQuotaExceeded { .. }));
}

/// 409 on POST /clients is a strict reject even when the existing client
/// is owned by the same tenant: two consumers colliding on a name must
/// not silently share credentials or graft scopes onto each other's
/// client. Recovery from an Ambiguous half-create is revoke → create.
#[tokio::test]
async fn create_409_yields_invalid_input_even_for_same_tenant_owner() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // quota lookup → empty
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    // POST → 409
    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(409))
        .expect(1)
        .mount(&server)
        .await;

    // No ownership reconcile: the exact-clientId lookup must never fire,
    // even though it would report this tenant as the owner.
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": CLIENT_UUID,
            "attributes": { "cf.provisioning.tenant_id": [tenant.to_string()] },
        }])))
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("name collision must reject");
    assert!(
        matches!(
            &err,
            PluginError::SaInvalidInput { detail, field: Some(f) }
                if f == "name" && detail.contains("already exists")
        ),
        "expected SaInvalidInput 'already exists', got {err:?}"
    );
}

/// A 401 on the post-create uuid lookup must reach the reactive-401
/// wrapper (token re-mint + one retry) instead of being swallowed into
/// `AmbiguousCreated` inside the closure.
#[tokio::test]
async fn create_lookup_401_after_post_is_reminted_and_retried() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // quota lookup → empty
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    // POST → 201
    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;

    // exact lookup: first attempt → 401 (expired token), retry → rep.
    // Lower priority number = higher precedence in wiremock-rs.
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": CLIENT_UUID}])))
        .mount(&server)
        .await;

    // SA user fetch
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
        })))
        .mount(&server)
        .await;

    // SA attrs PUT
    Mock::given(method("PUT"))
        .and(path(format!("/admin/realms/platform/users/{SA_USER_UUID}")))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    // secret read
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "secret", "value": "s3cr3t"})),
        )
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let creds = facade
        .create_inner(&ctx, &req)
        .await
        .expect("401 on lookup must re-mint and retry, not fail Ambiguous");
    assert_eq!(creds.client_secret.expose_secret(), "s3cr3t");
}

/// Mirror of `bind_admin_user_to_tenant`'s hijack guard: refuse to
/// overwrite a foreign `tenant_id` already present on the SA user
/// (hand-edited / inconsistent KC state).
#[tokio::test]
async fn create_refuses_to_overwrite_foreign_sa_user_tenant_id() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let other = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // quota lookup → empty
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    // POST → 201
    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;

    // exact lookup → rep
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": CLIENT_UUID}])))
        .mount(&server)
        .await;

    // SA user carries a FOREIGN tenant_id
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
            "attributes": { "tenant_id": [other.to_string()] },
        })))
        .mount(&server)
        .await;

    // The guard must reject BEFORE any PUT
    Mock::given(method("PUT"))
        .and(path(format!("/admin/realms/platform/users/{SA_USER_UUID}")))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("foreign SA tenant_id must refuse");
    assert!(
        matches!(
            &err,
            PluginError::AmbiguousCreated {
                stage: AmbiguousStage::KcSaAttrSet,
                detail,
            } if detail.contains("refusing to overwrite")
        ),
        "expected KcSaAttrSet guard refusal, got {err:?}"
    );
}

#[tokio::test]
async fn create_409_foreign_owner_yields_invalid_input() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();

    // quota lookup → empty
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    // No scopes — skip pre-flight list fetch

    // POST → 409 (strict reject — no ownership reconcile follows)
    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(409))
        .expect(1)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("foreign owner must reject");
    assert!(
        matches!(err, PluginError::SaInvalidInput { field: Some(ref f), .. } if f == "name"),
        "unexpected err: {err:?}"
    );
}

/// A transient-looking response to the create POST is still ambiguous: KC may
/// have committed the client before an intermediary produced the 503. The
/// transport must not replay the POST and turn that uncertainty into a 409
/// invalid-input rejection.
#[tokio::test]
async fn create_503_then_409_is_not_replayed_and_remains_ambiguous() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();

    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(503).set_body_string("service unavailable"))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(409).set_body_string("already exists"))
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("uncertain create must remain ambiguous");

    assert!(
        matches!(
            err,
            PluginError::AmbiguousCreated {
                stage: AmbiguousStage::KcClientCreate,
                ..
            }
        ),
        "expected KcClientCreate ambiguity, got {err:?}"
    );
}

#[tokio::test]
async fn create_sa_attr_put_failure_is_ambiguous_with_stage() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // quota lookup → empty
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    // No scopes — skip pre-flight

    // POST → 201
    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;

    // exact lookup → rep
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": CLIENT_UUID}])))
        .mount(&server)
        .await;

    // SA user fetch → ok
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
        })))
        .mount(&server)
        .await;

    // SA attrs PUT → 500
    Mock::given(method("PUT"))
        .and(path(format!("/admin/realms/platform/users/{SA_USER_UUID}")))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("must fail");
    assert!(
        matches!(
            err,
            PluginError::AmbiguousCreated {
                stage: AmbiguousStage::KcSaAttrSet,
                ref detail,
            } if detail.contains(&client_id)
        ),
        "expected AmbiguousCreated{{stage: KcSaAttrSet, detail contains client_id}}; got {err:?}",
    );
}

#[tokio::test]
async fn create_allowlisted_scope_missing_in_realm_is_config_error_preflight() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();

    // quota lookup → empty
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    // scopes list → does NOT contain "mon:metrics:write"
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/client-scopes"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"id": SCOPE_UUID, "name": "other:scope"}])),
        )
        .mount(&server)
        .await;

    // POST must NOT be called
    let post_mock = Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount_as_scoped(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req = IdpProvisionServiceAccountRequest::new(
        sa_tenant_ctx(tenant),
        "metrics".into(),
        vec!["mon:metrics:write".into()],
    );
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("must fail pre-flight");
    assert!(
        matches!(err, PluginError::Config { .. }),
        "expected Config error, got {err:?}"
    );
    // Verify no POST happened — wiremock checks expect(0) on drop.
    drop(post_mock);
}

// -----------------------------------------------------------------------
// rotate / revoke / list tests (Task 5)
// -----------------------------------------------------------------------

/// Mount an exact clientId lookup that returns the given owner in attributes.
async fn mount_owned_client_lookup(server: &MockServer, client_id: &str, owner: Uuid) {
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": CLIENT_UUID,
            "clientId": client_id,
            "attributes": { "cf.provisioning.tenant_id": [owner.to_string()] },
        }])))
        .mount(server)
        .await;
}

#[tokio::test]
async fn rotate_returns_new_secret_for_owned_client() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    mount_owned_client_lookup(&server, &client_id, tenant).await;

    Mock::given(method("POST"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "secret", "value": "n3w"})),
        )
        .expect(1)
        .mount(&server)
        .await;

    // Healthy account: SA attrs already bound → no repair PUT.
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
            "attributes": {
                "tenant_id": [tenant.to_string()],
                "user_type": ["gts.cf.core.security.subject_service.v1~"],
            },
        })))
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path(format!("/admin/realms/platform/users/{SA_USER_UUID}")))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let creds = facade
        .rotate_secret_inner(&ctx, tenant, &client_id)
        .await
        .expect("rotate must succeed");
    assert_eq!(creds.client_secret.expose_secret(), "n3w");
    assert_eq!(creds.client_id, client_id);
    assert_eq!(creds.subject_id.to_string(), SA_USER_UUID);
    assert!(
        creds
            .token_url
            .ends_with("/realms/platform/protocol/openid-connect/token")
    );
}

/// Deletion race: client vanished between the ownership lookup and the
/// SA-user read → terminal `NotFound`, not a retryable-looking `CleanFailure`
/// (mirrors the 404/410 mapping of the secret POST and revoke paths).
#[tokio::test]
async fn rotate_sa_user_404_yields_sa_not_found() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    mount_owned_client_lookup(&server, &client_id, tenant).await;

    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .rotate_secret_inner(&ctx, tenant, &client_id)
        .await
        .expect_err("deleted client must yield not-found");
    assert!(
        matches!(err, PluginError::SaNotFound { .. }),
        "expected SaNotFound, got {err:?}"
    );
}

/// Rotate on a half-created account (create failed before the SA-attr
/// bind) refuses to hand out credentials. Rotate cannot reconstruct the
/// originally requested scopes, so the documented recovery is revoke → create.
#[tokio::test]
async fn rotate_rejects_unbound_sa_attributes() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    mount_owned_client_lookup(&server, &client_id, tenant).await;

    // SA user WITHOUT bound attributes — half-created account.
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
        })))
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path(format!("/admin/realms/platform/users/{SA_USER_UUID}")))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "secret", "value": "n3w"})),
        )
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .rotate_secret_inner(&ctx, tenant, &client_id)
        .await
        .expect_err("rotate must reject an incomplete account");
    assert!(
        matches!(err, PluginError::SaInvalidInput { field: Some(ref f), .. } if f == "client_id"),
        "expected SaInvalidInput{{field: client_id}}, got {err:?}"
    );
}

/// Migration safety: an account provisioned under a previous subject-type
/// constant must stay rotatable.
///
/// `user_type` is a deployment-wide classification constant, so its value
/// says nothing about whether *this* account was fully provisioned — only
/// its presence does. Keying account health on equality with the current
/// constant would mean a future rename retroactively marks every existing
/// account corrupt, and since only `rotate_secret` consults the flag the
/// breakage is lopsided: rotate fails fleet-wide while list and revoke keep
/// working, with re-issuing every live credential as the documented
/// recovery. The literal below is the pre-rename value this guards.
#[tokio::test]
async fn rotate_tolerates_a_legacy_user_type_value() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    mount_owned_client_lookup(&server, &client_id, tenant).await;

    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
            "attributes": {
                "tenant_id": [tenant.to_string()],
                // Stale value from before the subject-type rename.
                "user_type": ["gts.cf.core.security.subject_service_principal.v1~"],
            },
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "secret", "value": "n3w"})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let creds = facade
        .rotate_secret_inner(&ctx, tenant, &client_id)
        .await
        .expect("a legacy user_type value must not make an account unrotatable");
    assert_eq!(creds.client_secret.expose_secret(), "n3w");
}

/// The presence check still has teeth: a blank marker is not a marker, so it
/// reads as a half-created account rather than as a legacy value.
#[tokio::test]
async fn rotate_rejects_blank_user_type() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    mount_owned_client_lookup(&server, &client_id, tenant).await;

    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
            "attributes": {
                "tenant_id": [tenant.to_string()],
                "user_type": ["   "],
            },
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "secret", "value": "n3w"})),
        )
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .rotate_secret_inner(&ctx, tenant, &client_id)
        .await
        .expect_err("a blank user_type must not count as bound");
    assert!(
        matches!(err, PluginError::SaInvalidInput { field: Some(ref f), .. } if f == "client_id"),
        "expected SaInvalidInput{{field: client_id}}, got {err:?}"
    );
}

/// The `tenant_id` half is still an equality check, not a presence check —
/// relaxing `user_type` must not relax the ownership marker with it.
#[tokio::test]
async fn rotate_rejects_sa_user_bound_to_another_tenant() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    mount_owned_client_lookup(&server, &client_id, tenant).await;

    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
            "attributes": {
                // Present and well-formed, but a different tenant.
                "tenant_id": [Uuid::new_v4().to_string()],
                "user_type": ["gts.cf.core.security.subject_service.v1~"],
            },
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "secret", "value": "n3w"})),
        )
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .rotate_secret_inner(&ctx, tenant, &client_id)
        .await
        .expect_err("a foreign tenant_id marker must still refuse");
    assert!(
        matches!(err, PluginError::SaInvalidInput { field: Some(ref f), .. } if f == "client_id"),
        "expected SaInvalidInput{{field: client_id}}, got {err:?}"
    );
}

#[tokio::test]
async fn rotate_foreign_tenant_yields_sa_not_found() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let other = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // Owned by a DIFFERENT tenant
    mount_owned_client_lookup(&server, &client_id, other).await;

    // POST must never be called
    Mock::given(method("POST"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"value": "should-not-matter"})),
        )
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .rotate_secret_inner(&ctx, tenant, &client_id)
        .await
        .expect_err("foreign tenant must yield not-found");
    assert!(
        matches!(err, PluginError::SaNotFound { .. }),
        "expected SaNotFound, got {err:?}"
    );
}

#[tokio::test]
async fn rotate_non_service_account_client_yields_sa_not_found() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = "realm-admin-client";

    mount_owned_client_lookup(&server, client_id, tenant).await;

    Mock::given(method("POST"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": "nope"})))
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .rotate_secret_inner(&ctx, tenant, client_id)
        .await
        .expect_err("non-SP client id must yield not-found");
    assert!(
        matches!(err, PluginError::SaNotFound { .. }),
        "expected SaNotFound, got {err:?}"
    );
}

#[tokio::test]
async fn rotate_unknown_client_yields_sa_not_found() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // Exact lookup returns empty array
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .rotate_secret_inner(&ctx, tenant, &client_id)
        .await
        .expect_err("unknown client must yield not-found");
    assert!(
        matches!(err, PluginError::SaNotFound { .. }),
        "expected SaNotFound, got {err:?}"
    );
}

#[tokio::test]
async fn revoke_deletes_owned_client_and_maps_kc_404_to_not_found() {
    // Case 1: owned client, DELETE → 204 ⇒ Ok(())
    {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let client_id = format!("svc-{tenant}-metrics");

        mount_owned_client_lookup(&server, &client_id, tenant).await;

        Mock::given(method("DELETE"))
            .and(path(format!(
                "/admin/realms/platform/clients/{CLIENT_UUID}"
            )))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let facade = build_facade(&server, sa_cfg());
        let ctx = build_system_ctx(Uuid::nil());
        facade
            .revoke_inner(&ctx, tenant, &client_id)
            .await
            .expect("revoke must succeed on 204");
    }

    // Case 2: owned client, DELETE → 404 ⇒ SaNotFound with "already absent"
    {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let client_id = format!("svc-{tenant}-metrics");

        mount_owned_client_lookup(&server, &client_id, tenant).await;

        Mock::given(method("DELETE"))
            .and(path(format!(
                "/admin/realms/platform/clients/{CLIENT_UUID}"
            )))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let facade = build_facade(&server, sa_cfg());
        let ctx = build_system_ctx(Uuid::nil());
        let err = facade
            .revoke_inner(&ctx, tenant, &client_id)
            .await
            .expect_err("404 from KC must map to SaNotFound");
        assert!(
            matches!(
                &err,
                PluginError::SaNotFound { detail } if detail.contains("already absent")
            ),
            "expected SaNotFound with 'already absent', got {err:?}"
        );
    }
}

#[tokio::test]
async fn list_returns_tenant_accounts_with_scopes() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let prefix = format!("svc-{tenant}-");

    mount_client_search(
        &server,
        vec![
            json!({
                "id": CLIENT_UUID,
                "clientId": format!("{prefix}metrics"),
                "enabled": true,
                "defaultClientScopes": ["mon:metrics:write"],
                "attributes": { "cf.provisioning.tenant_id": [tenant.to_string()] },
            }),
            json!({
                "id": "44444444-4444-4444-4444-444444444444",
                "clientId": "unrelated-client",
                "enabled": true,
                "defaultClientScopes": [],
            }),
        ],
    )
    .await;
    mount_user_search(
        &server,
        tenant,
        vec![sa_user_rep(tenant, "metrics", SA_USER_UUID)],
    )
    .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let list = facade
        .list_inner(&ctx, tenant)
        .await
        .expect("list must succeed");
    assert_eq!(list.len(), 1, "substring-match noise must be filtered out");
    assert_eq!(list[0].client_id, format!("{prefix}metrics"));
    assert!(list[0].enabled);
    assert_eq!(list[0].scopes, vec!["mon:metrics:write"]);
}

/// One owned client as the Keycloak client search reports it.
fn owned_client_rep(tenant: Uuid, client_uuid: Uuid, name: &str) -> serde_json::Value {
    json!({
        "id": client_uuid,
        "clientId": format!("svc-{tenant}-{name}"),
        "enabled": true,
        "serviceAccountsEnabled": true,
        "defaultClientScopes": [],
        "attributes": { "cf.provisioning.tenant_id": [tenant.to_string()] },
    })
}

/// The service-account user of account `name`, provisioned completely, as the
/// Keycloak user search reports it.
fn sa_user_rep(tenant: Uuid, name: &str, id: impl std::fmt::Display) -> serde_json::Value {
    json!({
        "id": id.to_string(),
        "username": format!("service-account-svc-{tenant}-{name}"),
        "attributes": {
            "tenant_id": [tenant.to_string()],
            "user_type": ["gts.cf.core.security.subject_service.v1~"],
        },
    })
}

async fn mount_client_search(server: &MockServer, clients: Vec<serde_json::Value>) {
    mount_clients(server, &Rows::new(clients)).await;
}

/// The user search for `tenant`, matched on the whole query.
async fn mount_user_search(server: &MockServer, tenant: Uuid, users: Vec<serde_json::Value>) {
    mount_users(server, tenant, &Rows::new(users)).await;
}

async fn mount_users(server: &MockServer, tenant: Uuid, users: &Rows) {
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/users"))
        .and(query_param(
            "username",
            format!("service-account-svc-{tenant}-"),
        ))
        .and(query_param("q", format!("tenant_id:{tenant}")))
        .and(query_param("max", "100"))
        .respond_with(users.clone())
        .mount(server)
        .await;
}

async fn mount_sa_user(
    server: &MockServer,
    client_uuid: impl std::fmt::Display,
    response: ResponseTemplate,
) {
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{client_uuid}/service-account-user"
        )))
        .respond_with(response)
        .mount(server)
        .await;
}

/// `(user searches, service-account-user reads)` the server has received.
async fn subject_requests(server: &MockServer) -> (usize, usize) {
    let requests = server
        .received_requests()
        .await
        .expect("request recording is on");
    let count = |suffix: &str| {
        requests
            .iter()
            .filter(|r| r.url.path().ends_with(suffix))
            .count()
    };
    (count("/platform/users"), count("/service-account-user"))
}

/// Accounts for a listing: name, client uuid, subject.
fn accounts(count: usize) -> Vec<(String, Uuid, Uuid)> {
    (0..count)
        .map(|i| (format!("acct{i:03}"), Uuid::new_v4(), Uuid::new_v4()))
        .collect()
}

fn client_rows(tenant: Uuid, accounts: &[(String, Uuid, Uuid)]) -> Rows {
    Rows::new(
        accounts
            .iter()
            .map(|(name, client, _)| owned_client_rep(tenant, *client, name))
            .collect(),
    )
}

fn user_reps(tenant: Uuid, accounts: &[(String, Uuid, Uuid)]) -> Vec<serde_json::Value> {
    accounts
        .iter()
        .map(|(name, _, subject)| sa_user_rep(tenant, name, subject))
        .collect()
}

/// The listing of `accounts` with every subject reported.
fn all_settled(accounts: &[(String, Uuid, Uuid)]) -> Vec<(String, Option<Uuid>)> {
    accounts
        .iter()
        .map(|(name, _, subject)| (name.clone(), Some(*subject)))
        .collect()
}

async fn list_subjects(server: &MockServer, tenant: Uuid) -> Vec<(String, Option<Uuid>)> {
    build_facade(server, sa_cfg())
        .list_inner(&build_system_ctx(Uuid::nil()), tenant)
        .await
        .expect("list must succeed")
        .into_iter()
        .map(|a| (a.name, a.subject_id))
        .collect()
}

/// The cost of a listing: the pages of the client search up to an empty one,
/// and the pages of the user search until every account is settled. No read
/// per account.
#[tokio::test]
async fn list_reads_subjects_a_page_at_a_time() {
    for (count, client_pages, user_pages) in [(6, 2, 1), (100, 2, 1), (101, 3, 2)] {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let accounts = accounts(count);
        let clients = client_rows(tenant, &accounts);
        mount_clients(&server, &clients).await;
        // Not the client order: the listing must not follow the user search.
        let mut users = user_reps(tenant, &accounts);
        users.reverse();
        mount_user_search(&server, tenant, users).await;

        let listed = list_subjects(&server, tenant).await;

        assert_eq!(listed, all_settled(&accounts));
        assert_eq!(clients.pages(), client_pages, "{count} accounts");
        assert_eq!(
            subject_requests(&server).await,
            (user_pages, 0),
            "{count} accounts"
        );
    }
}

/// A page can be short although more rows follow. Whether the left-out row
/// still counts in the next window or not, no other account may be missed or
/// listed twice.
#[tokio::test]
async fn list_goes_on_after_a_short_page_of_clients() {
    for still_counted in [false, true] {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let mut accounts = accounts(250);
        let clients = client_rows(tenant, &accounts);
        let (_, left_out, _) = accounts.remove(40);
        clients.0.lock().left_out = vec![left_out];
        clients.0.lock().still_counted = still_counted;
        mount_clients(&server, &clients).await;
        mount_user_search(&server, tenant, user_reps(tenant, &accounts)).await;

        let listed = list_subjects(&server, tenant).await;

        assert_eq!(listed, all_settled(&accounts), "counted: {still_counted}");
        assert_eq!(clients.pages(), 4, "counted: {still_counted}");
    }
}

/// A short page of users must not leave the rest to one read per account.
#[tokio::test]
async fn list_goes_on_after_a_short_page_of_users() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let accounts = accounts(150);
    mount_clients(&server, &client_rows(tenant, &accounts)).await;
    let users = Rows::new(user_reps(tenant, &accounts));
    let (_, client, subject) = accounts[40];
    users.0.lock().left_out = vec![subject];
    mount_users(&server, tenant, &users).await;
    mount_sa_user(
        &server,
        client,
        ResponseTemplate::new(200).set_body_json(json!({"id": subject})),
    )
    .await;

    let listed = list_subjects(&server, tenant).await;

    assert_eq!(listed, all_settled(&accounts));
    assert_eq!(
        subject_requests(&server).await,
        (3, 1),
        "only the left-out account is read on its own"
    );
}

/// Every second account is settled by the search; the others are read one by
/// one, more of them than are read at a time, and the first ones answer last.
/// A listing in completion order would come out shuffled.
#[tokio::test]
async fn list_reports_each_subject_in_provider_order() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let accounts = accounts(12);
    mount_client_search(
        &server,
        accounts
            .iter()
            .map(|(name, client, _)| owned_client_rep(tenant, *client, name))
            .collect(),
    )
    .await;
    let mut users = Vec::new();
    for (i, (name, client, subject)) in (0u64..).zip(&accounts) {
        if i % 2 == 0 {
            users.push(sa_user_rep(tenant, name, subject));
        } else {
            let response = ResponseTemplate::new(200)
                .set_body_json(json!({"id": subject}))
                .set_delay(Duration::from_millis(300 - 20 * i));
            mount_sa_user(&server, client, response).await;
        }
    }
    mount_user_search(&server, tenant, users).await;

    let listed = list_subjects(&server, tenant).await;

    let expected: Vec<_> = accounts
        .into_iter()
        .map(|(name, _, subject)| (name, Some(subject)))
        .collect();
    assert_eq!(listed, expected);
    assert_eq!(subject_requests(&server).await, (2, 6));
}

/// A role is granted to the listed subject, so a user found by name counts
/// only if its managed attributes say it is a service account of this tenant.
/// Otherwise the subject comes from the read that Keycloak answers through
/// the client.
#[tokio::test]
async fn list_does_not_trust_a_user_found_by_name_alone() {
    let tenant = Uuid::new_v4();
    let service = "gts.cf.core.security.subject_service.v1~";
    let user = |attributes: serde_json::Value| {
        let mut rep = sa_user_rep(tenant, "ci", Uuid::new_v4());
        rep["attributes"] = attributes;
        rep
    };
    let with = |field: &str, value: serde_json::Value| {
        let mut rep = sa_user_rep(tenant, "ci", Uuid::new_v4());
        rep[field] = value;
        rep
    };
    let near = |name: &str| vec![sa_user_rep(tenant, name, Uuid::new_v4())];
    let cases = [
        ("no user found", vec![]),
        (
            "human user of this tenant",
            vec![user(
                json!({"tenant_id": [tenant.to_string()], "user_type": ["user"]}),
            )],
        ),
        (
            "human user of another tenant",
            vec![user(
                json!({"tenant_id": [Uuid::new_v4().to_string()], "user_type": ["user"]}),
            )],
        ),
        (
            "service account of another tenant",
            vec![user(
                json!({"tenant_id": [Uuid::new_v4().to_string()], "user_type": [service]}),
            )],
        ),
        (
            "two tenants on one user",
            vec![user(json!({
                "tenant_id": [tenant.to_string(), Uuid::new_v4().to_string()],
                "user_type": [service],
            }))],
        ),
        (
            "no user type",
            vec![user(json!({"tenant_id": [tenant.to_string()]}))],
        ),
        (
            "half-created, no attributes",
            vec![with("attributes", json!(null))],
        ),
        (
            "id that is not a uuid",
            vec![with("id", json!("f:ldap:ci"))],
        ),
        ("longer name", near("ci-2")),
        ("name inside a longer one", near("x-ci")),
        ("shorter name", near("c")),
    ];
    for (case, users) in cases {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let client = Uuid::new_v4();
        mount_client_search(&server, vec![owned_client_rep(tenant, client, "ci")]).await;
        let searches = 1 + usize::from(!users.is_empty());
        mount_user_search(&server, tenant, users).await;
        mount_sa_user(
            &server,
            client,
            ResponseTemplate::new(200).set_body_json(json!({"id": SA_USER_UUID})),
        )
        .await;

        let listed = list_subjects(&server, tenant).await;

        let subject: Uuid = SA_USER_UUID.parse().expect("uuid");
        assert_eq!(listed, [("ci".to_owned(), Some(subject))], "{case}");
        assert_eq!(subject_requests(&server).await, (searches, 1), "{case}");
    }
}

/// Keycloak stores user names in lower case, client ids as they were given.
#[tokio::test]
async fn list_matches_the_lower_case_user_name_of_a_client() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    mount_client_search(
        &server,
        vec![owned_client_rep(tenant, Uuid::new_v4(), "HandMade")],
    )
    .await;
    let subject = Uuid::new_v4();
    mount_user_search(
        &server,
        tenant,
        vec![sa_user_rep(tenant, "handmade", subject)],
    )
    .await;

    let listed = list_subjects(&server, tenant).await;

    assert_eq!(listed, [("HandMade".to_owned(), Some(subject))]);
    assert_eq!(subject_requests(&server).await, (1, 0));
}

#[tokio::test]
async fn list_leaves_out_a_client_deleted_between_the_two_reads() {
    for gone in [404, 410] {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let clients = ["before", "vanished", "after"].map(|name| (name, Uuid::new_v4()));
        mount_client_search(
            &server,
            clients
                .iter()
                .map(|(name, client)| owned_client_rep(tenant, *client, name))
                .collect(),
        )
        .await;
        mount_user_search(
            &server,
            tenant,
            ["before", "after"]
                .map(|name| sa_user_rep(tenant, name, Uuid::new_v4()))
                .to_vec(),
        )
        .await;
        mount_sa_user(&server, clients[1].1, ResponseTemplate::new(gone)).await;

        let listed = list_subjects(&server, tenant).await;

        let names: Vec<_> = listed.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["before", "after"], "kc {gone}");
        assert!(listed.iter().all(|(_, subject)| subject.is_some()));
    }
}

/// Keycloak has no service-account user for such a client and answers the
/// read with 400, so the listing must not ask.
#[tokio::test]
async fn list_keeps_an_account_with_service_accounts_switched_off() {
    for with_other_account in [true, false] {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let off = Uuid::new_v4();
        let mut clients = vec![owned_client_rep(tenant, off, "off")];
        clients[0]["serviceAccountsEnabled"] = json!(false);
        if with_other_account {
            clients.push(owned_client_rep(tenant, Uuid::new_v4(), "on"));
        }
        mount_client_search(&server, clients).await;
        mount_user_search(
            &server,
            tenant,
            vec![sa_user_rep(tenant, "on", SA_USER_UUID)],
        )
        .await;
        mount_sa_user(
            &server,
            off,
            ResponseTemplate::new(400).set_body_json(json!({
                "errorMessage": "Service account not enabled for the client"
            })),
        )
        .await;

        let list = build_facade(&server, sa_cfg())
            .list_inner(&build_system_ctx(Uuid::nil()), tenant)
            .await
            .expect("the listing must survive a switched-off account");

        assert_eq!(list[0].client_id, build_client_id(tenant, "off"));
        assert_eq!(list[0].subject_id, None);
        assert_eq!(list.len(), 1 + usize::from(with_other_account));
        assert!(list[1..].iter().all(|a| a.subject_id.is_some()));
        assert_eq!(
            subject_requests(&server).await,
            (usize::from(with_other_account), 0),
            "nothing to look up means no search"
        );
    }
}

/// Mounts the accounts `good` and `odd`. Keycloak has no user for `odd` in the
/// search and answers the reads of its user with 409 and then with `second`.
async fn mount_conflicting_account(server: &MockServer, tenant: Uuid, second: ResponseTemplate) {
    mount_bootstrap_token(server).await;
    let odd = Uuid::new_v4();
    mount_client_search(
        server,
        vec![
            owned_client_rep(tenant, odd, "odd"),
            owned_client_rep(tenant, Uuid::new_v4(), "good"),
        ],
    )
    .await;
    mount_user_search(
        server,
        tenant,
        vec![sa_user_rep(tenant, "good", SA_USER_UUID)],
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{odd}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(409))
        .up_to_n_times(1)
        .mount(server)
        .await;
    mount_sa_user(server, odd, second).await;
}

/// The user of `odd` was deleted and another user took its name. The account
/// has no subject and must not hide the others.
#[tokio::test]
async fn list_keeps_an_account_whose_user_name_was_taken() {
    let server = MockServer::start().await;
    let tenant = Uuid::new_v4();
    mount_conflicting_account(&server, tenant, ResponseTemplate::new(409)).await;

    let good = SA_USER_UUID.parse().expect("uuid");
    assert_eq!(
        list_subjects(&server, tenant).await,
        [("odd".to_owned(), None), ("good".to_owned(), Some(good))]
    );
    assert_eq!(
        subject_requests(&server).await.1,
        2,
        "one more read, not more"
    );
}

/// Two listings read the user of `odd` at the same time after it was deleted.
/// Keycloak creates it for one and answers the other with 409. The account has
/// a subject, so the listing must report it.
#[tokio::test]
async fn list_reports_a_subject_that_another_read_created() {
    let server = MockServer::start().await;
    let tenant = Uuid::new_v4();
    let subject = Uuid::new_v4();
    mount_conflicting_account(
        &server,
        tenant,
        ResponseTemplate::new(200).set_body_json(json!({ "id": subject })),
    )
    .await;

    assert_eq!(
        list_subjects(&server, tenant).await[0],
        ("odd".to_owned(), Some(subject))
    );
}

/// The second read decides: if it fails, nothing is known about the subject.
#[tokio::test]
async fn list_fails_when_the_read_after_a_conflict_fails() {
    for (case, second) in unusable_answers() {
        let server = MockServer::start().await;
        let tenant = Uuid::new_v4();
        mount_conflicting_account(&server, tenant, second).await;

        assert_list_fails(&server, tenant, case).await;
    }
}

/// Answers that must fail a listing, wherever Keycloak gives them.
fn unusable_answers() -> [(&'static str, ResponseTemplate); 5] {
    [
        ("5xx", ResponseTemplate::new(503).set_body_string("kc down")),
        ("403", ResponseTemplate::new(403)),
        ("401 after the retry", ResponseTemplate::new(401)),
        ("400", ResponseTemplate::new(400)),
        (
            "body that is not JSON",
            ResponseTemplate::new(200).set_body_string("<html>"),
        ),
    ]
}

/// List and check that the call fails as one failed operation.
async fn assert_list_fails(server: &MockServer, tenant: Uuid, case: &str) {
    let sa_rec = RecordingSpMetrics::new();
    let fail_rec = RecordingFailureMetrics::new();
    let facade = build_facade_with_metrics(
        server,
        sa_cfg(),
        Arc::clone(&sa_rec) as _,
        Arc::clone(&fail_rec) as _,
    );
    let err = facade
        .list_inner(&build_system_ctx(Uuid::nil()), tenant)
        .await
        .err()
        .unwrap_or_else(|| panic!("{case}: the listing must fail"));

    assert!(matches!(err, PluginError::KcRest { .. }), "{case}: {err:?}");
    let ops: Vec<_> = sa_rec.recorded().into_iter().map(|(op, _)| op).collect();
    assert_eq!(ops, [SaOp::List], "{case}: one operation, whatever it read");
    assert_eq!(fail_rec.recorded().len(), 1, "{case}: one failure");
}

/// An unreadable subject fails the listing: an entry without one would
/// read as "this account has no subject".
#[tokio::test]
async fn list_fails_when_one_subject_cannot_be_read() {
    let no_id = (
        "user without an id",
        ResponseTemplate::new(200).set_body_json(json!({"username": "x"})),
    );
    for (case, response) in unusable_answers().into_iter().chain([no_id]) {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let bad = Uuid::new_v4();
        mount_client_search(
            &server,
            vec![
                owned_client_rep(tenant, Uuid::new_v4(), "good"),
                owned_client_rep(tenant, bad, "bad"),
            ],
        )
        .await;
        mount_user_search(
            &server,
            tenant,
            vec![sa_user_rep(tenant, "good", SA_USER_UUID)],
        )
        .await;
        mount_sa_user(&server, bad, response).await;

        assert_list_fails(&server, tenant, case).await;
    }
}

/// A failed search is a provider failure, not a reason to read every account
/// one by one.
#[tokio::test]
async fn list_fails_when_the_user_search_fails() {
    let gone = ("404", ResponseTemplate::new(404));
    for (case, response) in unusable_answers().into_iter().chain([gone]) {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let client = Uuid::new_v4();
        mount_client_search(&server, vec![owned_client_rep(tenant, client, "ci")]).await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(response)
            .mount(&server)
            .await;
        mount_sa_user(
            &server,
            client,
            ResponseTemplate::new(200).set_body_json(json!({"id": SA_USER_UUID})),
        )
        .await;

        assert_list_fails(&server, tenant, case).await;
        assert_eq!(subject_requests(&server).await.1, 0, "{case}");
    }
}

/// The quota gate and the deprovision purge need the clients, not their
/// subjects.
#[tokio::test]
async fn quota_and_purge_do_not_read_subjects() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    mount_clients(&server, &client_rows(tenant, &accounts(10))).await;

    let facade = build_facade(&server, sa_cfg());
    let err = create_one_more(&facade, tenant).await;
    assert!(
        matches!(err, PluginError::SaQuotaExceeded { .. }),
        "{err:?}"
    );
    let deleted = facade
        .purge_tenant_accounts(tenant)
        .await
        .expect("purge must succeed");

    assert_eq!(deleted, 10);
    assert_eq!(subject_requests(&server).await, (0, 0));
}

async fn create_one_more(facade: &ServiceAccountFacade, tenant: Uuid) -> PluginError {
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "one-more".into(), vec![]);
    facade
        .create_inner(&build_system_ctx(Uuid::nil()), &req)
        .await
        .expect_err("create must be refused")
}

/// 159 of 160 accounts are visible: the quota check must count all of them
/// over a short page, and none twice when the pages overlap.
#[tokio::test]
async fn quota_counts_past_a_short_page_and_nothing_twice() {
    for still_counted in [false, true] {
        for (quota, full) in [(159, true), (160, false)] {
            let server = MockServer::start().await;
            mount_bootstrap_token(&server).await;
            let tenant = Uuid::new_v4();
            let accounts = accounts(160);
            let clients = client_rows(tenant, &accounts);
            clients.0.lock().left_out = vec![accounts[40].1];
            clients.0.lock().still_counted = still_counted;
            mount_clients(&server, &clients).await;
            // A create that passes the quota check ends here.
            Mock::given(method("POST"))
                .and(path("/admin/realms/platform/clients"))
                .respond_with(ResponseTemplate::new(409))
                .mount(&server)
                .await;

            let mut cfg = sa_cfg();
            cfg.per_tenant_quota = quota;
            let err = create_one_more(&build_facade(&server, cfg), tenant).await;

            assert_eq!(
                matches!(err, PluginError::SaQuotaExceeded { .. }),
                full,
                "quota {quota}, counted: {still_counted}: {err:?}"
            );
        }
    }
}

#[tokio::test]
async fn list_is_empty_for_tenant_without_accounts() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();

    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let list = facade
        .list_inner(&ctx, tenant)
        .await
        .expect("list must succeed");
    assert!(list.is_empty());
}

#[tokio::test]
async fn create_quota_lookup_5xx_is_kc_rest() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();

    // quota GET → 503
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(503).set_body_string("service unavailable"))
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("5xx must fail");
    assert!(
        matches!(err, PluginError::KcRest { .. }),
        "expected KcRest error, got {err:?}"
    );
}

#[tokio::test]
async fn revoke_foreign_tenant_yields_sa_not_found() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let other = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // Owned by a DIFFERENT tenant
    mount_owned_client_lookup(&server, &client_id, other).await;

    // DELETE must never be called
    Mock::given(method("DELETE"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}"
        )))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .revoke_inner(&ctx, tenant, &client_id)
        .await
        .expect_err("foreign tenant must yield not-found");
    assert!(
        matches!(err, PluginError::SaNotFound { .. }),
        "expected SaNotFound, got {err:?}"
    );
}

#[tokio::test]
async fn revoke_non_service_account_client_yields_sa_not_found() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = "realm-admin-client";

    mount_owned_client_lookup(&server, client_id, tenant).await;

    Mock::given(method("DELETE"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}"
        )))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let err = facade
        .revoke_inner(&ctx, tenant, client_id)
        .await
        .expect_err("non-SP client id must yield not-found");
    assert!(
        matches!(err, PluginError::SaNotFound { .. }),
        "expected SaNotFound, got {err:?}"
    );
}

// -----------------------------------------------------------------------
// purge (tenant-deprovision cascade) tests
// -----------------------------------------------------------------------

/// Deprovision cascade: deletes every owned `svc-<tenant>-` client,
/// tolerates the concurrent-delete 404, skips substring/foreign noise.
#[tokio::test]
async fn purge_deletes_owned_clients_and_tolerates_races() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let [owned, raced, foreign] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    // Substring noise: the prefix matches but the owner is foreign.
    let mut stray = owned_client_rep(tenant, foreign, "stray");
    stray["attributes"] = json!({ "cf.provisioning.tenant_id": [Uuid::new_v4().to_string()] });
    let clients = Rows::new(vec![
        owned_client_rep(tenant, owned, "metrics"),
        owned_client_rep(tenant, raced, "push"),
        stray,
    ]);
    // A concurrent revoke removes this one first, so the purge gets a 404.
    let revoked = clients.clone();
    Mock::given(method("DELETE"))
        .and(path(format!("/admin/realms/platform/clients/{raced}")))
        .respond_with(move |_: &Request| {
            revoked.remove(&raced.to_string());
            ResponseTemplate::new(404)
        })
        .expect(1)
        .mount(&server)
        .await;
    mount_clients(&server, &clients).await;

    let facade = build_facade(&server, sa_cfg());
    let deleted = facade
        .purge_tenant_accounts(tenant)
        .await
        .expect("purge must succeed");
    assert_eq!(deleted, 1);
    assert_eq!(clients.ids(), [foreign.to_string()]);
}

/// A credential must not outlive its tenant because another deletion ran at
/// the same time: neither behind a short page, nor in a row that moved up past
/// the walk when a row on an earlier page was deleted.
#[tokio::test]
async fn purge_leaves_no_client_behind_while_others_are_deleted() {
    for still_counted in [false, true] {
        for deleted_before_page in [1, 2, 3] {
            let server = MockServer::start().await;
            mount_bootstrap_token(&server).await;
            let tenant = Uuid::new_v4();
            let accounts = accounts(250);
            let clients = client_rows(tenant, &accounts);
            {
                let mut state = clients.0.lock();
                state.left_out = vec![accounts[40].1];
                state.still_counted = still_counted;
                state.deleted_before_page = Some((deleted_before_page, accounts[7].1));
            }
            mount_clients(&server, &clients).await;

            build_facade(&server, sa_cfg())
                .purge_tenant_accounts(tenant)
                .await
                .expect("purge must succeed");

            // The left-out row stands for a client that is already gone.
            let left: Vec<_> = clients
                .ids()
                .into_iter()
                .filter(|id| *id != accounts[40].1.to_string())
                .collect();
            assert!(
                left.is_empty(),
                "counted: {still_counted}, page {deleted_before_page}: {left:?}"
            );
        }
    }
}

/// Deletes that never take effect must end in an error the deprovision caller
/// retries, not in a loop and not in a success.
#[tokio::test]
async fn purge_gives_up_when_clients_stay_listed() {
    for status in [204, 404] {
        let server = MockServer::start().await;
        mount_bootstrap_token(&server).await;
        let tenant = Uuid::new_v4();
        let clients = client_rows(tenant, &accounts(2));
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        mount_clients(&server, &clients).await;

        let err = build_facade(&server, sa_cfg())
            .purge_tenant_accounts(tenant)
            .await
            .expect_err("clients are left");

        assert!(
            matches!(
                err,
                PluginError::AmbiguousCreated {
                    stage: AmbiguousStage::KcClientDelete,
                    ..
                }
            ),
            "kc {status}: {err:?}"
        );
        assert_eq!(clients.pages(), 20, "ten passes of two pages");
    }
}

/// A KC failure mid-purge propagates so the deprovision caller retries.
#[tokio::test]
async fn purge_propagates_kc_failures() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();

    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(503).set_body_string("kc down"))
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let err = facade
        .purge_tenant_accounts(tenant)
        .await
        .expect_err("kc failure must propagate");
    assert!(
        matches!(err, PluginError::KcRest { .. }),
        "expected KcRest, got {err:?}"
    );
}

// -----------------------------------------------------------------------
// Owned-client pagination tests
// -----------------------------------------------------------------------

/// The owned-client walk MUST page to exhaustion.
///
/// Without an explicit `first`/`max` the query is bounded by Keycloak's own
/// server-side default, and every caller of `list_owned_reps` truncates
/// silently: the quota gate under-counts, `list` hides accounts, and the
/// deprovision purge leaves live credentials behind a torn-down tenant.
///
/// The fixture serves a FULL first page (`max` rows) and one row more.
#[tokio::test]
async fn list_owned_reps_pages_past_the_first_full_page() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    // The production page size plus one, so that a change to it forces a look
    // at this test.
    let clients = client_rows(tenant, &accounts(101));
    mount_clients(&server, &clients).await;

    let deleted = build_facade(&server, sa_cfg())
        .purge_tenant_accounts(tenant)
        .await
        .expect("purge must succeed");
    assert_eq!(deleted, 101, "purge must delete every client");
    // The purge repeats its walk until a walk finds nothing, so the total
    // alone passes a walk that stops early. One full walk asks for three
    // pages (first=0, 100, 101) and the walk that confirms the tenant is empty
    // asks for one. A walk that stops after a full or a short page asks for
    // three in all.
    assert_eq!(
        clients.pages(),
        4,
        "the first walk must page past the first full page"
    );
    assert_eq!(clients.ids(), Vec::<String>::new());
}

// -----------------------------------------------------------------------
// URL component encoding tests
// -----------------------------------------------------------------------

/// A realm name reaches `admin_base` as a PATH segment, and `cfg.realm` is
/// free-form operator config. The query-style encoder this replaced turned a
/// space into `+`, which is a literal `+` in a path — so the adapter would
/// address a realm that does not exist while looking like it worked.
#[tokio::test]
async fn realm_with_reserved_characters_is_percent_encoded_in_the_path() {
    let server = MockServer::start().await;
    let tenant = Uuid::new_v4();

    let mut cfg = sa_cfg();
    cfg.realm = "tenant realm/one".into();

    // `%20`, not `+`; `%2F`, not a path separator that would split the segment.
    let encoded_realm = "tenant%20realm%2Fone";
    mount_bootstrap_token(&server).await;
    Mock::given(method("GET"))
        .and(path(format!("/admin/realms/{encoded_realm}/clients")))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&server)
        .await;

    let facade = build_facade(&server, cfg);
    facade
        .purge_tenant_accounts(tenant)
        .await
        .expect("the encoded realm path must be the one requested");
}

// -----------------------------------------------------------------------
// Metric emission tests
// -----------------------------------------------------------------------

#[tokio::test]
async fn create_happy_path_emits_sa_op_duration_no_failure() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": CLIENT_UUID}])))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": SA_USER_UUID,
            "username": format!("service-account-{client_id}"),
        })))
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path(format!("/admin/realms/platform/users/{SA_USER_UUID}")))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/client-secret"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "secret", "value": "s3cr3t"})),
        )
        .mount(&server)
        .await;

    let sa_rec = RecordingSpMetrics::new();
    let fail_rec = RecordingFailureMetrics::new();
    let facade = build_facade_with_metrics(
        &server,
        ServiceAccountConfig::default(),
        Arc::clone(&sa_rec) as _,
        Arc::clone(&fail_rec) as _,
    );
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    facade.create_inner(&ctx, &req).await.expect("must succeed");

    let sa_calls = sa_rec.recorded();
    assert_eq!(sa_calls.len(), 1, "exactly one sa_op_duration call");
    assert_eq!(sa_calls[0].0, SaOp::Create);
    assert!(sa_calls[0].1 >= 0.0);
    assert!(fail_rec.recorded().is_empty(), "no failure on success path");
}

#[tokio::test]
async fn create_quota_reject_emits_failure_sa_create_sa_quota_exceeded() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let prefix = format!("svc-{tenant}-");
    let existing: Vec<_> = (0..10)
        .map(|i| {
            json!({
                "id": Uuid::new_v4(),
                "clientId": format!("{prefix}sa{i}"),
                "attributes": { "cf.provisioning.tenant_id": [tenant.to_string()] },
            })
        })
        .collect();

    mount_clients(&server, &Rows::new(existing)).await;

    let sa_rec = RecordingSpMetrics::new();
    let fail_rec = RecordingFailureMetrics::new();
    let facade = build_facade_with_metrics(
        &server,
        ServiceAccountConfig::default(),
        Arc::clone(&sa_rec) as _,
        Arc::clone(&fail_rec) as _,
    );
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("quota must reject");

    // Duration is recorded on failures too (mirrors user_op_duration) so
    // outage-time latency stays visible in the histogram.
    let sa_calls = sa_rec.recorded();
    assert_eq!(sa_calls.len(), 1, "duration recorded on the error path");
    assert_eq!(sa_calls[0].0, SaOp::Create);
    let failures = fail_rec.recorded();
    assert_eq!(failures.len(), 1);
    assert!(matches!(failures[0].0, PluginOp::SaCreate));
    assert_eq!(failures[0].1, "sa_quota_exceeded");
}

/// Persistent 401 on SA-attrs GET (both wrapper attempts) → AmbiguousCreated{KcSaAttrSet}.
/// The wrapper retries once on 401; the SA user endpoint returns 401 unconditionally,
/// so the post-mutation escape is re-tagged Ambiguous at the `create_inner` call site.
#[tokio::test]
async fn create_sa_attrs_persistent_401_is_ambiguous() {
    let server = MockServer::start().await;
    mount_bootstrap_token(&server).await;
    let tenant = Uuid::new_v4();
    let client_id = format!("svc-{tenant}-metrics");

    // quota → empty
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("search", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    // POST → 201
    Mock::given(method("POST"))
        .and(path("/admin/realms/platform/clients"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;

    // exact lookup → rep
    Mock::given(method("GET"))
        .and(path("/admin/realms/platform/clients"))
        .and(query_param("clientId", client_id.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": CLIENT_UUID}])))
        .mount(&server)
        .await;

    // SA user GET → always 401 (both wrapper attempts)
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/clients/{CLIENT_UUID}/service-account-user"
        )))
        .respond_with(ResponseTemplate::new(401).set_body_string("Unauthorized"))
        .mount(&server)
        .await;

    let facade = build_facade(&server, sa_cfg());
    let ctx = build_system_ctx(Uuid::nil());
    let req =
        IdpProvisionServiceAccountRequest::new(sa_tenant_ctx(tenant), "metrics".into(), vec![]);
    let err = facade
        .create_inner(&ctx, &req)
        .await
        .expect_err("persistent 401 must yield Ambiguous");
    assert!(
        matches!(
            err,
            PluginError::AmbiguousCreated {
                stage: AmbiguousStage::KcSaAttrSet,
                ..
            }
        ),
        "expected AmbiguousCreated{{stage: KcSaAttrSet}}; got {err:?}",
    );
}
