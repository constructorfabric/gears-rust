use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use chrono::{DateTime, Utc};
use event_broker_sdk::{EventV1, GtsTypeId};
use secrecy::ExposeSecret;
use serde_json::json;
use uuid::Uuid;

use crate::consumer::group_context;
use crate::phase::PhaseSpec;
use crate::producer::batch_context;

use super::{AuthDocument, GrantTransport, TokenError, TokenManager};

const TOKEN_URL: &str = "https://keycloak:8443/realms/eb-perf/protocol/openid-connect/token";
const SUBJECT_TYPE: &str = "gts.cf.perf.identity.user.v1~";
const T_A: &str = "00000000-0000-0000-0000-00000000000a";
const T_B: &str = "00000000-0000-0000-0000-00000000000b";
const BASE_NS: u64 = 1_700_000_000_000_000_000;
const LIFETIME_S: u64 = 300;
const HALF_NS: u64 = 150_000_000_000;
const FLAT_TYPE: &str = "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~";

/// One recorded `post_form`, so a test can assert the exact grant it caused.
#[derive(Debug, Clone)]
struct GrantRecord {
    url: String,
    fields: Vec<(String, String)>,
    ca_pem: Vec<u8>,
}

/// A transport that records every grant and returns scripted `(status, body)` answers.
struct FakeGrantTransport {
    grants: Mutex<Vec<GrantRecord>>,
    responses: Mutex<VecDeque<(u16, String)>>,
}

impl FakeGrantTransport {
    fn scripted(responses: impl IntoIterator<Item = (u16, String)>) -> Self {
        Self {
            grants: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().collect()),
        }
    }

    fn empty() -> Self {
        Self::scripted(std::iter::empty())
    }

    fn grants(&self) -> Vec<GrantRecord> {
        self.grants.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl GrantTransport for FakeGrantTransport {
    async fn post_form(
        &self,
        url: &str,
        fields: &[(&str, &str)],
        ca_pem: &[u8],
    ) -> Result<(u16, String), TokenError> {
        let fields = fields
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        self.grants.lock().unwrap().push(GrantRecord {
            url: url.to_owned(),
            fields,
            ca_pem: ca_pem.to_vec(),
        });
        Ok(self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("every grant has a scripted response"))
    }
}

/// A success answer with `token` and a lifetime of `expires_in` seconds.
fn granted(token: &str, expires_in: u64) -> (u16, String) {
    (
        200,
        json!({"access_token": token, "expires_in": expires_in}).to_string(),
    )
}

fn ca_path() -> String {
    format!("{}/Cargo.toml", env!("CARGO_MANIFEST_DIR"))
}

fn env_map() -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert("EB_PERF_IDP_CA".to_owned(), ca_path());
    env.insert(
        "EB_PERF_WORKER_A_SECRET".to_owned(),
        "<EB_PERF_WORKER_A_SECRET>".to_owned(),
    );
    env.insert(
        "EB_PERF_WORKER_B_SECRET".to_owned(),
        "<EB_PERF_WORKER_B_SECRET>".to_owned(),
    );
    env.insert(
        "EB_PERF_USER_1_1".to_owned(),
        "<EB_PERF_USER_1_1>".to_owned(),
    );
    env.insert(
        "EB_PERF_USER_2_1".to_owned(),
        "<EB_PERF_USER_2_1>".to_owned(),
    );
    env
}

fn document_json(endpoint: &str) -> String {
    json!({
        "token_endpoint": endpoint,
        "audience": "event-broker",
        "user_client_id": "eb-perf-cli",
        "workers": [
            {"tenant": T_A, "client_id": "eb-perf-worker-a", "secret_env": "EB_PERF_WORKER_A_SECRET"},
            {"tenant": T_B, "client_id": "eb-perf-worker-b", "secret_env": "EB_PERF_WORKER_B_SECRET"}
        ],
        "users": [
            {"tenant": T_A, "username": "eb-perf-u1-1", "password_env": "EB_PERF_USER_1_1"},
            {"tenant": T_B, "username": "eb-perf-u2-1", "password_env": "EB_PERF_USER_2_1"}
        ]
    })
    .to_string()
}

fn document() -> AuthDocument {
    serde_json::from_str(&document_json(TOKEN_URL)).unwrap()
}

fn clock() -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(BASE_NS))
}

fn manager_with(transport: &Arc<FakeGrantTransport>, now: Arc<AtomicU64>) -> TokenManager {
    let env = env_map();
    let lookup = |name: &str| env.get(name).cloned();
    TokenManager::from_document_with_transport(document(), &lookup, transport.clone())
        .unwrap()
        .with_now(now)
}

fn tenant(text: &str) -> Uuid {
    Uuid::parse_str(text).unwrap()
}

fn field<'a>(record: &'a GrantRecord, key: &str) -> &'a str {
    record
        .fields
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
        .unwrap()
}

fn event(tenant: Uuid) -> EventV1 {
    EventV1::builder_for(GtsTypeId::new(FLAT_TYPE), json!({"kind": "flat"}))
        .id(Uuid::from_u128(1))
        .subject_tenant(tenant)
        .source("eb-perf-loadgen")
        .subject("run-1/event-1")
        .subject_type_of(GtsTypeId::new(SUBJECT_TYPE))
        .occurred_at(
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        )
        .build()
        .unwrap()
}

#[tokio::test]
async fn test_a_client_credentials_grant_sends_the_client_secret_and_returns_the_token() {
    let transport = Arc::new(FakeGrantTransport::scripted([granted(
        "token-a", LIFETIME_S,
    )]));
    let manager = manager_with(&transport, clock());

    let token = manager.worker(tenant(T_A)).await.unwrap();

    assert_eq!(token.expose_secret(), "token-a");
    let grants = transport.grants();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].url, TOKEN_URL);
    assert_eq!(
        grants[0].fields,
        vec![
            ("grant_type".to_owned(), "client_credentials".to_owned()),
            ("client_id".to_owned(), "eb-perf-worker-a".to_owned()),
            (
                "client_secret".to_owned(),
                "<EB_PERF_WORKER_A_SECRET>".to_owned()
            ),
            ("audience".to_owned(), "event-broker".to_owned()),
        ]
    );
    assert_eq!(grants[0].ca_pem, std::fs::read(ca_path()).unwrap());
}

#[tokio::test]
async fn test_a_password_grant_sends_the_user_credentials_and_returns_the_token() {
    let transport = Arc::new(FakeGrantTransport::scripted([granted(
        "user-token",
        LIFETIME_S,
    )]));
    let manager = manager_with(&transport, clock());

    let token = manager.user(tenant(T_A), "eb-perf-u1-1").await.unwrap();

    assert_eq!(token.expose_secret(), "user-token");
    let grants = transport.grants();
    assert_eq!(grants.len(), 1);
    assert_eq!(
        grants[0].fields,
        vec![
            ("grant_type".to_owned(), "password".to_owned()),
            ("client_id".to_owned(), "eb-perf-cli".to_owned()),
            ("username".to_owned(), "eb-perf-u1-1".to_owned()),
            ("password".to_owned(), "<EB_PERF_USER_1_1>".to_owned()),
            ("audience".to_owned(), "event-broker".to_owned()),
        ]
    );
}

#[tokio::test]
async fn test_a_grant_refused_by_the_idp_is_an_error_naming_the_status_not_the_body() {
    let transport = Arc::new(FakeGrantTransport::scripted([(
        401,
        json!({"error": "invalid_client"}).to_string(),
    )]));
    let manager = manager_with(&transport, clock());

    let err = manager.worker(tenant(T_A)).await.unwrap_err();

    assert_eq!(
        err.to_string(),
        "the token endpoint answered with status 401"
    );
    assert!(!err.to_string().contains("invalid_client"));
}

#[tokio::test]
async fn test_a_token_is_reused_until_it_nears_expiry() {
    let now = clock();
    let transport = Arc::new(FakeGrantTransport::scripted([granted(
        "token-a", LIFETIME_S,
    )]));
    let manager = manager_with(&transport, Arc::clone(&now));

    let first = manager.worker(tenant(T_A)).await.unwrap();
    now.store(BASE_NS + 100_000_000_000, Ordering::Relaxed);
    let second = manager.worker(tenant(T_A)).await.unwrap();

    assert_eq!(first.expose_secret(), second.expose_secret());
    assert_eq!(transport.grants().len(), 1);
}

#[tokio::test]
async fn test_a_token_within_half_its_lifetime_is_replaced() {
    let now = clock();
    let transport = Arc::new(FakeGrantTransport::scripted([
        granted("token-a-1", LIFETIME_S),
        granted("token-a-2", LIFETIME_S),
    ]));
    let manager = manager_with(&transport, Arc::clone(&now));

    let first = manager.worker(tenant(T_A)).await.unwrap();
    now.store(BASE_NS + HALF_NS, Ordering::Relaxed);
    let second = manager.worker(tenant(T_A)).await.unwrap();

    assert_ne!(first.expose_secret(), second.expose_secret());
    assert_eq!(second.expose_secret(), "token-a-2");
    assert_eq!(transport.grants().len(), 2);
}

#[tokio::test]
async fn test_invalidate_drops_the_cached_token() {
    let transport = Arc::new(FakeGrantTransport::scripted([
        granted("token-a-1", LIFETIME_S),
        granted("token-a-2", LIFETIME_S),
    ]));
    let manager = manager_with(&transport, clock());

    let first = manager.worker(tenant(T_A)).await.unwrap();
    manager.invalidate(tenant(T_A)).await;
    let second = manager.worker(tenant(T_A)).await.unwrap();

    assert_ne!(first.expose_secret(), second.expose_secret());
    assert_eq!(second.expose_secret(), "token-a-2");
    assert_eq!(transport.grants().len(), 2);
}

#[test]
fn test_a_missing_secret_env_or_unreadable_idp_ca_is_a_config_error_naming_the_variable() {
    let mut env = env_map();
    env.remove("EB_PERF_WORKER_A_SECRET");
    let lookup = |name: &str| env.get(name).cloned();
    let err = TokenManager::from_document(document(), &lookup).unwrap_err();
    assert_eq!(
        err.to_string(),
        "environment variable EB_PERF_WORKER_A_SECRET is not set or empty"
    );

    let mut env = env_map();
    env.insert(
        "EB_PERF_IDP_CA".to_owned(),
        "/nonexistent/eb-perf-ca.pem".to_owned(),
    );
    let lookup = |name: &str| env.get(name).cloned();
    let err = TokenManager::from_document(document(), &lookup).unwrap_err();
    assert!(err.to_string().contains("EB_PERF_IDP_CA"));
    assert!(err.to_string().contains("/nonexistent/eb-perf-ca.pem"));
}

#[test]
fn test_an_empty_worker_secret_or_user_password_is_a_config_error_naming_the_variable() {
    let refusal = |name: &str| {
        let mut env = env_map();
        env.insert(name.to_owned(), String::new());
        let lookup = |name: &str| env.get(name).cloned();
        TokenManager::from_document(document(), &lookup)
            .unwrap_err()
            .to_string()
    };

    assert_eq!(
        [
            refusal("EB_PERF_WORKER_B_SECRET"),
            refusal("EB_PERF_USER_1_1")
        ],
        [
            "environment variable EB_PERF_WORKER_B_SECRET is not set or empty",
            "environment variable EB_PERF_USER_1_1 is not set or empty",
        ]
    );
}

#[tokio::test]
async fn test_the_auth_document_is_parsed_with_every_worker_and_user() {
    let transport = Arc::new(FakeGrantTransport::scripted([
        granted("worker-a", LIFETIME_S),
        granted("worker-b", LIFETIME_S),
        granted("user-u1", LIFETIME_S),
        granted("user-u2", LIFETIME_S),
    ]));
    let manager = manager_with(&transport, clock());

    assert_eq!(
        manager.worker(tenant(T_A)).await.unwrap().expose_secret(),
        "worker-a"
    );
    assert_eq!(
        manager.worker(tenant(T_B)).await.unwrap().expose_secret(),
        "worker-b"
    );
    assert_eq!(
        manager
            .user(tenant(T_A), "eb-perf-u1-1")
            .await
            .unwrap()
            .expose_secret(),
        "user-u1"
    );
    assert_eq!(
        manager
            .user(tenant(T_B), "eb-perf-u2-1")
            .await
            .unwrap()
            .expose_secret(),
        "user-u2"
    );

    let grants = transport.grants();
    assert_eq!(grants.len(), 4);
    assert_eq!(field(&grants[0], "client_id"), "eb-perf-worker-a");
    assert_eq!(field(&grants[1], "client_id"), "eb-perf-worker-b");
    assert_eq!(field(&grants[2], "client_id"), "eb-perf-cli");
    assert_eq!(field(&grants[2], "username"), "eb-perf-u1-1");
    assert_eq!(field(&grants[3], "client_id"), "eb-perf-cli");
    assert_eq!(field(&grants[3], "username"), "eb-perf-u2-1");
}

#[test]
fn test_a_duplicate_worker_tenant_is_refused() {
    let doc: AuthDocument = serde_json::from_value(json!({
        "token_endpoint": TOKEN_URL,
        "audience": "event-broker",
        "user_client_id": "eb-perf-cli",
        "workers": [
            {"tenant": T_A, "client_id": "eb-perf-worker-a", "secret_env": "EB_PERF_WORKER_A_SECRET"},
            {"tenant": T_A, "client_id": "eb-perf-worker-a2", "secret_env": "EB_PERF_WORKER_A2_SECRET"}
        ],
        "users": []
    }))
    .unwrap();
    let env = env_map();
    let lookup = |name: &str| env.get(name).cloned();

    let err = TokenManager::from_document_with_transport(
        doc,
        &lookup,
        Arc::new(FakeGrantTransport::empty()),
    )
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        format!("duplicate worker tenant {T_A} in the auth document")
    );
}

#[tokio::test]
async fn test_a_worker_token_is_chosen_by_the_batch_tenant() {
    let transport = Arc::new(FakeGrantTransport::scripted([
        granted("token-a", LIFETIME_S),
        granted("token-b", LIFETIME_S),
    ]));
    let manager = manager_with(&transport, clock());

    let ctx_a = batch_context(&manager, &[event(tenant(T_A))])
        .await
        .unwrap();
    let ctx_b = batch_context(&manager, &[event(tenant(T_B))])
        .await
        .unwrap();

    assert_eq!(ctx_a.bearer_token().unwrap().expose_secret(), "token-a");
    assert_eq!(ctx_b.bearer_token().unwrap().expose_secret(), "token-b");
    let grants = transport.grants();
    assert_eq!(grants.len(), 2);
    assert_eq!(field(&grants[0], "client_id"), "eb-perf-worker-a");
    assert_eq!(field(&grants[1], "client_id"), "eb-perf-worker-b");
}

#[tokio::test]
async fn test_a_consumer_uses_the_worker_token_of_its_first_tenant() {
    let transport = Arc::new(FakeGrantTransport::scripted([granted(
        "token-a", LIFETIME_S,
    )]));
    let manager = manager_with(&transport, clock());

    let ctx = group_context(&manager, &entire_tenant_spec(), 0)
        .await
        .unwrap();

    assert_eq!(ctx.bearer_token().unwrap().expose_secret(), "token-a");
    let grants = transport.grants();
    assert_eq!(grants.len(), 1);
    assert_eq!(field(&grants[0], "client_id"), "eb-perf-worker-a");
}

#[tokio::test]
async fn test_debug_of_a_token_manager_never_prints_a_token() {
    let transport = Arc::new(FakeGrantTransport::scripted([granted(
        "secret-token-value",
        LIFETIME_S,
    )]));
    let manager = manager_with(&transport, clock());
    let _ = manager.worker(tenant(T_A)).await.unwrap();

    let debug = format!("{manager:?}");

    assert!(debug.starts_with("TokenManager"));
    assert!(!debug.contains("secret-token-value"));
}

#[tokio::test]
async fn test_a_grant_error_never_carries_the_client_secret() {
    let transport = Arc::new(FakeGrantTransport::scripted([(
        500,
        "<EB_PERF_WORKER_A_SECRET>".to_owned(),
    )]));
    let manager = manager_with(&transport, clock());

    let err = manager.worker(tenant(T_A)).await.unwrap_err();

    assert_eq!(
        err.to_string(),
        "the token endpoint answered with status 500"
    );
    assert!(!err.to_string().contains("<EB_PERF_WORKER_A_SECRET>"));
}

#[test]
fn test_a_non_https_token_endpoint_is_refused() {
    let doc: AuthDocument =
        serde_json::from_str(&document_json("http://idp.example/token")).unwrap();
    let env = env_map();
    let lookup = |name: &str| env.get(name).cloned();

    let err = TokenManager::from_document_with_transport(
        doc,
        &lookup,
        Arc::new(FakeGrantTransport::empty()),
    )
    .unwrap_err();

    assert_eq!(
        err.to_string(),
        "the token endpoint http://idp.example/token is not https"
    );
}

const SUBJECT: &str = "55555555-5555-4555-8555-555555555555";

/// A JWT with the payload `{"sub": subject}` and a signature nothing checks.
fn jwt(subject: &str) -> String {
    let payload = serde_json::to_vec(&json!({"sub": subject})).unwrap();
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
    format!("header.{encoded}.signature")
}

fn granted_jwt(subject: &str, expires_in: u64) -> (u16, String) {
    granted(&jwt(subject), expires_in)
}

fn phase_json(producers: &str, consumers: &str) -> String {
    json!({
        "run_id": "6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c",
        "phase": {"index": 2, "name": "fan-out", "scenario": "fan-out"},
        "broker_url": "http://eb-standalone-1:8080",
        "consumers_start_at_unix_ns": 1000,
        "start_at_unix_ns": 2000,
        "end_at_unix_ns": 3000,
        "drain_deadline_unix_ns": 4000,
        "quiet_period_ms": 5000,
        "request_timeout_ms": 10000,
        "partition_key": "tenant_id",
        "tenants": [T_A, T_B],
        "batch": {"max_size": 100, "max_payload_bytes": 1_048_576},
        "encoding": "text",
        "topics": [
            {"id": "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
             "event_types": [
                {"id": FLAT_TYPE, "shape": "flat", "params": {"fields": 3}, "weight": 1,
                 "body": {"distribution": "fixed", "bytes": 31}}]}
        ],
        "producers": serde_json::from_str::<serde_json::Value>(producers).unwrap(),
        "consumers": serde_json::from_str::<serde_json::Value>(consumers).unwrap(),
        "prefill": null
    })
    .to_string()
}

/// A phase whose producers and consumers both use the user-scoped identity class.
fn user_scoped_spec() -> PhaseSpec {
    PhaseSpec::from_json(&phase_json(
        r#"{"count": 2, "keys": 4, "mode": "stateless", "identity": "user_scoped",
            "subject_type": "gts.cf.perf.identity.user.v1~",
            "batch_size": 1, "rate": {"kind": "closed", "events_per_second": null, "profile": null},
            "topics": [0]}"#,
        r#"{"groups": 2, "members_per_group": 1, "transport": "multipart", "start": "latest",
            "ownership": "only_mine", "topics": [0]}"#,
    ))
    .unwrap()
}

/// A phase whose consumers read every event of the named tenants.
fn entire_tenant_spec() -> PhaseSpec {
    PhaseSpec::from_json(&phase_json(
        "null",
        r#"{"groups": 2, "members_per_group": 1, "transport": "multipart", "start": "latest",
            "topics": [0]}"#,
    ))
    .unwrap()
}

#[test]
fn test_a_user_scoped_index_binds_to_the_user_of_its_share() {
    let transport = Arc::new(FakeGrantTransport::empty());
    let manager = manager_with(&transport, clock());

    let producer = manager.producer_user(2, 4).unwrap();
    let group = manager.group_user(5, 4).unwrap();

    assert_eq!(
        (producer.tenant, producer.username.as_str()),
        (tenant(T_B), "eb-perf-u2-1")
    );
    assert_eq!(
        (group.tenant, group.username.as_str()),
        (tenant(T_A), "eb-perf-u1-1")
    );
}

#[tokio::test]
async fn test_prime_mints_every_tenant_worker_and_every_user_of_a_user_scoped_phase() {
    let transport = Arc::new(FakeGrantTransport::scripted(
        std::iter::repeat_with(|| granted_jwt(SUBJECT, 300)).take(4),
    ));
    let manager = manager_with(&transport, clock());

    manager.prime(&user_scoped_spec()).await.unwrap();

    let grants = transport.grants();
    assert_eq!(grants.len(), 4);
    assert_eq!(
        grants
            .iter()
            .filter(|grant| field(grant, "grant_type") == "client_credentials")
            .count(),
        2
    );
    assert_eq!(
        grants
            .iter()
            .filter(|grant| field(grant, "grant_type") == "password")
            .count(),
        2
    );
}

#[tokio::test]
async fn test_a_user_context_is_built_from_the_subject_of_the_minted_token() {
    let transport = Arc::new(FakeGrantTransport::scripted([granted_jwt(SUBJECT, 300)]));
    let manager = manager_with(&transport, clock());

    let (context, subject) = manager
        .user_context(tenant(T_A), "eb-perf-u1-1")
        .await
        .unwrap();

    assert_eq!(subject, Uuid::parse_str(SUBJECT).unwrap());
    assert_eq!(context.subject_id(), Uuid::parse_str(SUBJECT).unwrap());
    assert_eq!(context.subject_tenant_id(), tenant(T_A));
    assert_eq!(
        context
            .bearer_token()
            .map(|token| token.expose_secret().to_owned()),
        Some(jwt(SUBJECT))
    );
}

#[tokio::test]
async fn test_a_token_without_a_subject_is_refused() {
    let token = "header.eyJleHAiOjF9.signature";
    let transport = Arc::new(FakeGrantTransport::scripted([granted(token, 300)]));
    let manager = manager_with(&transport, clock());

    let refused = manager
        .user_context(tenant(T_A), "eb-perf-u1-1")
        .await
        .unwrap_err();

    assert_eq!(refused.to_string(), "the token has no sub");
}

#[tokio::test]
async fn test_a_token_that_is_not_a_jwt_is_refused() {
    let transport = Arc::new(FakeGrantTransport::scripted([granted("opaque-token", 300)]));
    let manager = manager_with(&transport, clock());

    let refused = manager
        .user_context(tenant(T_A), "eb-perf-u1-1")
        .await
        .unwrap_err();

    assert_eq!(refused.to_string(), "the token is not a JWT");
}
