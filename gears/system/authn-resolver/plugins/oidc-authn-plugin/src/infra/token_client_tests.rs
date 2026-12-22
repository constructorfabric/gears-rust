use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use authn_resolver_sdk::ScopeSet;
use httpmock::prelude::{GET, HttpMockResponse, MockServer, POST};
use serde_json::json;

use super::*;
use crate::config::{TrustedIssuerEntry, TrustedIssuerInput, default_retry_policy_config};
use crate::domain::metrics::test_harness::MetricsHarness;
use crate::infra::circuit_breaker::{HostCircuitBreakers, host_key};
use toolkit_resilience::circuit_breaker::State;

fn make_s2s_config(discovery_url: impl AsRef<str>) -> S2sConfig {
    S2sConfig {
        discovery_url: url::Url::parse(discovery_url.as_ref())
            .expect("test S2S discovery URL should parse"),
        token_cache_ttl_secs: 300,
        token_cache_max_entries: 100,
    }
}

fn make_issuer_trust(issuer: String) -> IssuerTrustConfig {
    IssuerTrustConfig::from_inputs_allowing_insecure_http_for_tests([TrustedIssuerInput {
        entry: TrustedIssuerEntry::Issuer(issuer),
        discovery_url: None,
        expected_audience: Vec::new(),
        jose_typ: None,
        clock_skew_leeway_secs: None,
    }])
    .expect("test issuer trust should build")
}

struct SequencedTokenEndpoint {
    server: MockServer,
    calls: Arc<AtomicUsize>,
}

impl SequencedTokenEndpoint {
    fn endpoint(&self) -> String {
        self.server.url("/token")
    }

    fn calls(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.calls)
    }
}

fn spawn_sequenced_token_endpoint(
    sequence: Vec<(u16, Option<&'static str>)>,
) -> anyhow::Result<SequencedTokenEndpoint> {
    let server = MockServer::start();
    let endpoint = server.url("/token");
    url::Url::parse(&endpoint)?;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_mock = Arc::clone(&calls);

    server.mock(move |when, then| {
        when.method(POST).path("/token");
        then.respond_with(move |_| {
            let index = calls_for_mock.fetch_add(1, Ordering::SeqCst);
            let (status, retry_after) = sequence
                .get(index)
                .copied()
                .or_else(|| sequence.last().copied())
                .unwrap_or((500, None));
            token_endpoint_response(status, retry_after)
        });
    });

    Ok(SequencedTokenEndpoint { server, calls })
}

fn token_endpoint_response(status: u16, retry_after: Option<&str>) -> HttpMockResponse {
    let body = if status == 200 {
        json!({
            "access_token": "retry-token",
            "token_type": "Bearer",
            "expires_in": 300,
        })
    } else {
        json!({ "error": "transient" })
    };

    let mut response = HttpMockResponse::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(value) = retry_after {
        response = response.header("Retry-After", value);
    }
    response.build()
}

fn make_discovery(client: crate::infra::idp_http::IdpHttpClient) -> Arc<OidcDiscovery> {
    Arc::new(OidcDiscovery::new_allowing_insecure_http_for_tests(
        3600,
        10,
        client,
        default_retry_policy_config(),
    ))
}

fn make_request(client_id: &str, client_secret: &str) -> ClientCredentialsRequest {
    ClientCredentialsRequest::new(client_id, client_secret)
}

fn token_client(retry_policy: RetryPolicyConfig) -> TokenClient {
    let client = crate::infra::idp_http::IdpHttpClient::insecure_for_tests();
    let discovery = make_discovery(client.clone());
    TokenClient::new(
        client,
        discovery,
        make_s2s_config("https://s2s.example.com"),
        retry_policy,
    )
}

/// One POST to a token endpoint answering `status` with `body`.
async fn answer_to(status: u16, body: &str) -> (Result<TokenEndpointAnswer, AuthNError>, usize) {
    let server = MockServer::start();
    let body = body.to_owned();
    let mock = server.mock(move |when, then| {
        when.method(POST).path("/token");
        then.status(status)
            .header("content-type", "application/json")
            .body(body);
    });
    let endpoint = url::Url::parse(&server.url("/token")).expect("endpoint");
    let result = token_client(default_retry_policy_config())
        .post_client_credentials(&endpoint, &make_request("svc", "secret"), "")
        .await;
    (result, mock.calls())
}

fn rejected_with(result: &Result<TokenEndpointAnswer, AuthNError>) -> Option<RejectionReason> {
    match result {
        Ok(TokenEndpointAnswer::Rejected(reason)) => Some(*reason),
        _ => None,
    }
}

struct CountingOidcServer {
    server: MockServer,
    token_calls: Arc<AtomicUsize>,
}

impl CountingOidcServer {
    fn discovery_url(&self) -> String {
        self.server.base_url()
    }

    fn token_calls(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.token_calls)
    }
}

fn spawn_counting_oidc_server_with_issuer_suffix(
    token_delay: Duration,
    issuer_suffix: &str,
) -> anyhow::Result<CountingOidcServer> {
    let server = MockServer::start();
    let base_url = server.base_url();
    url::Url::parse(&base_url)?;
    let issuer = format!("{base_url}{issuer_suffix}");
    let token_calls = Arc::new(AtomicUsize::new(0));

    let discovery_body = json!({
        "issuer": issuer,
        "jwks_uri": format!("{base_url}/certs"),
        "token_endpoint": format!("{base_url}/token"),
    });
    server.mock(move |when, then| {
        when.method(GET).path("/.well-known/openid-configuration");
        then.status(200)
            .header("content-type", "application/json")
            .json_body(discovery_body);
    });

    let token_calls_for_mock = Arc::clone(&token_calls);
    server.mock(move |when, then| {
        when.method(POST).path("/token");
        then.respond_with(move |_| {
            token_calls_for_mock.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(token_delay);
            HttpMockResponse::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(
                    json!({
                        "access_token": "single-flight-token",
                        "token_type": "Bearer",
                        "expires_in": 300,
                    })
                    .to_string(),
                )
                .build()
        });
    });

    Ok(CountingOidcServer {
        server,
        token_calls,
    })
}

#[tokio::test]
async fn post_to_unreachable_endpoint_returns_idp_unreachable() {
    let client = crate::infra::idp_http::IdpHttpClient::insecure_for_tests_with_timeout(
        Duration::from_millis(200),
    );
    let discovery = make_discovery(client.clone());
    let config = make_s2s_config("https://s2s.example.com");
    let tc = TokenClient::new(client, discovery, config, default_retry_policy_config());

    let request = make_request("svc", "secret");
    let scopes = "";
    let endpoint =
        url::Url::parse("http://127.0.0.1:1/token").expect("test endpoint URL should parse");
    let result = tc
        .post_client_credentials(&endpoint, &request, scopes)
        .await;
    assert_eq!(
        result.unwrap_err(),
        AuthNError::IdpUnreachable,
        "should return IdpUnreachable"
    );
}

#[tokio::test]
async fn a_401_without_a_known_error_is_a_refused_request() -> anyhow::Result<()> {
    let token_endpoint = spawn_sequenced_token_endpoint(vec![(401, None)])?;
    let client = crate::infra::idp_http::IdpHttpClient::insecure_for_tests();
    let discovery = make_discovery(client.clone());
    let config = make_s2s_config("https://s2s.example.com");
    let tc = TokenClient::new(client, discovery, config, default_retry_policy_config());
    let endpoint = url::Url::parse(&token_endpoint.endpoint())?;
    let request = make_request("svc", "secret");
    let scopes = "";

    let result = tc
        .post_client_credentials(&endpoint, &request, scopes)
        .await;

    assert!(
        matches!(result, Err(AuthNError::TokenEndpointRefused)),
        "{result:?}"
    );
    Ok(())
}

#[tokio::test]
async fn post_to_endpoint_with_invalid_json_returns_parse_failure() -> anyhow::Result<()> {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/token");
        then.status(200)
            .header("content-type", "application/json")
            .body("not-json");
    });
    let client = crate::infra::idp_http::IdpHttpClient::insecure_for_tests();
    let discovery = make_discovery(client.clone());
    let config = make_s2s_config("https://s2s.example.com");
    let tc = TokenClient::new(client, discovery, config, default_retry_policy_config());
    let endpoint = url::Url::parse(&server.url("/token"))?;
    let request = make_request("svc", "secret");
    let scopes = "";

    let result = tc
        .post_client_credentials(&endpoint, &request, scopes)
        .await;

    assert_eq!(result.unwrap_err(), AuthNError::TokenResponseParseFailed);
    Ok(())
}

#[tokio::test]
async fn token_endpoint_breaker_opens_after_retryable_failure_and_blocks_host() -> anyhow::Result<()>
{
    let token_endpoint = spawn_sequenced_token_endpoint(vec![(500, None)])?;
    let endpoint = token_endpoint.endpoint();
    let calls = token_endpoint.calls();
    let retry_policy = RetryPolicyConfig {
        max_retries: 0,
        backoff_base_ms: 1,
        backoff_factor: 1,
        max_backoff: std::time::Duration::from_millis(10),
        jitter: false,
    };
    let client = crate::infra::idp_http::IdpHttpClient::insecure_for_tests();
    let discovery = make_discovery(client.clone());
    let config = make_s2s_config("https://s2s.example.com");
    let breakers = Arc::new(
        HostCircuitBreakers::new(1, 30, MetricsHarness::new().metrics())
            .expect("test breaker config should be valid"),
    );
    let tc = TokenClient::new(client, discovery, config, retry_policy)
        .with_circuit_breakers(Arc::clone(&breakers));
    let endpoint_url = url::Url::parse(&endpoint)?;
    let request = make_request("svc", "secret");
    let scopes = "";

    let first = tc
        .post_client_credentials(&endpoint_url, &request, scopes)
        .await;
    assert_eq!(first.unwrap_err(), AuthNError::IdpUnreachable);
    assert_eq!(
        breakers.state_for_host(&host_key(&endpoint_url)),
        Some(State::Open)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let second = tc
        .post_client_credentials(&endpoint_url, &request, scopes)
        .await;
    assert_eq!(second.unwrap_err(), AuthNError::IdpUnreachable);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "open breaker should reject before making another token endpoint call"
    );

    Ok(())
}

#[tokio::test]
async fn exchange_rejects_untrusted_discovery_issuer_before_posting_credentials()
-> anyhow::Result<()> {
    let oidc_server = spawn_counting_oidc_server_with_issuer_suffix(
        Duration::from_millis(0),
        "/realms/untrusted",
    )?;
    let discovery_url = oidc_server.discovery_url();
    let token_calls = oidc_server.token_calls();
    let client = crate::infra::idp_http::IdpHttpClient::insecure_for_tests();
    let discovery = make_discovery(client.clone());
    let config = make_s2s_config(discovery_url.clone());
    let issuer_trust = make_issuer_trust(format!("{discovery_url}/realms/trusted"));
    let tc = TokenClient::new(client, discovery, config, default_retry_policy_config());

    let result = tc
        .exchange(&make_request("svc", "secret"), &issuer_trust)
        .await;

    assert_eq!(
        result.unwrap_err(),
        AuthNError::UntrustedIssuer,
        "untrusted discovery issuer should fail before token endpoint POST"
    );
    assert_eq!(
        token_calls.load(Ordering::SeqCst),
        0,
        "client credentials must not be posted when discovery issuer is untrusted"
    );
    Ok(())
}

#[tokio::test]
async fn a_5xx_or_429_is_not_retried_and_is_idp_unreachable() -> anyhow::Result<()> {
    for status in [500, 503, 429] {
        let token_endpoint =
            spawn_sequenced_token_endpoint(vec![(status, Some("1")), (200, None)])?;
        let calls = token_endpoint.calls();
        let tc = token_client(no_backoff_retries(3));
        let endpoint_url = url::Url::parse(&token_endpoint.endpoint())?;

        let result = tc
            .post_client_credentials(&endpoint_url, &make_request("svc", "secret"), "")
            .await;

        assert!(
            matches!(result, Err(AuthNError::IdpUnreachable)),
            "{status}: {result:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "{status}: one POST, no retry"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_bearer_token_is_issued_with_its_lifetime() {
    let (result, calls) = answer_to(
        200,
        r#"{"access_token":"tok","token_type":"bearer","expires_in":120,"scope":"ignored"}"#,
    )
    .await;
    match result {
        Ok(TokenEndpointAnswer::Issued(issued)) => {
            assert!(
                issued.access_token.expose_secret() == "tok",
                "the credential is the expected one"
            );
            assert_eq!(issued.expires_in, Some(Duration::from_secs(120)));
        }
        other => panic!("expected Issued, got {other:?}"),
    }
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn an_empty_or_non_bearer_token_is_unusable() {
    for body in [
        r#"{"access_token":"","token_type":"Bearer"}"#,
        r#"{"access_token":"tok","token_type":"mac"}"#,
        r#"{"access_token":"tok"}"#,
    ] {
        let (result, _) = answer_to(200, body).await;
        assert!(
            matches!(result, Err(AuthNError::TokenResponseUnusable)),
            "{body}: {result:?}"
        );
    }
}

#[tokio::test]
async fn known_credential_errors_are_rejections() {
    let cases = [
        (400, "invalid_client", RejectionReason::InvalidClient),
        (401, "invalid_client", RejectionReason::InvalidClient),
        (400, "invalid_scope", RejectionReason::InvalidScope),
        (
            400,
            "unauthorized_client",
            RejectionReason::UnauthorizedClient,
        ),
    ];
    for (status, error, reason) in cases {
        let body = format!(r#"{{"error":"{error}","error_description":"SENTINEL detail"}}"#);
        let (result, _) = answer_to(status, &body).await;
        assert_eq!(rejected_with(&result), Some(reason), "{status} {error}");
    }
}

#[tokio::test]
async fn other_refusals_are_request_or_configuration_errors() {
    let cases = [
        (400, r#"{"error":"invalid_request"}"#),
        (400, r#"{"error":"unsupported_grant_type"}"#),
        (400, r#"{"error":"something_new"}"#),
        (401, r#"{"error":"invalid_scope"}"#),
        (401, r#"{"error":"unauthorized_client"}"#),
        (400, "not json"),
    ];
    for (status, body) in cases {
        let (result, _) = answer_to(status, body).await;
        assert!(
            matches!(result, Err(AuthNError::TokenEndpointRefused)),
            "{status} {body}: {result:?}"
        );
    }
    for status in [403, 404, 409] {
        let (result, _) = answer_to(status, r#"{"error":"invalid_client"}"#).await;
        assert!(
            matches!(result, Err(AuthNError::TokenEndpointUnsuccessfulStatus(s)) if s == status),
            "{status}: {result:?}"
        );
    }
}

#[tokio::test]
async fn a_redirect_is_an_error_and_its_target_receives_nothing() {
    let target = MockServer::start();
    let target_mock = target.mock(|when, then| {
        when.any_request();
        then.status(200)
            .body(r#"{"access_token":"tok","token_type":"Bearer"}"#);
    });
    let server = MockServer::start();
    let location = target.url("/token");
    server.mock(move |when, then| {
        when.method(POST).path("/token");
        then.status(307).header("location", location);
    });
    let endpoint = url::Url::parse(&server.url("/token")).expect("endpoint");

    let result = token_client(default_retry_policy_config())
        .post_client_credentials(&endpoint, &make_request("svc", "secret"), "")
        .await;

    assert!(
        matches!(
            result,
            Err(AuthNError::TokenEndpointUnsuccessfulStatus(307))
        ),
        "{result:?}"
    );
    assert_eq!(target_mock.calls(), 0, "the secret was not forwarded");
}

#[tokio::test]
async fn a_same_origin_redirect_is_an_error_and_its_target_receives_nothing() {
    let server = MockServer::start();
    let target_mock = server.mock(|when, then| {
        when.path("/elsewhere");
        then.status(200)
            .body(r#"{"access_token":"tok","token_type":"Bearer"}"#);
    });
    for status in [307, 308] {
        let location = server.url("/elsewhere");
        let mut redirect = server.mock(move |when, then| {
            when.method(POST).path("/token");
            then.status(status).header("location", location);
        });
        let endpoint = url::Url::parse(&server.url("/token")).expect("endpoint");

        let result = token_client(default_retry_policy_config())
            .post_client_credentials(&endpoint, &make_request("svc", "secret"), "")
            .await;

        assert!(
            matches!(result, Err(AuthNError::TokenEndpointUnsuccessfulStatus(s)) if s == status),
            "{status}: {result:?}"
        );
        redirect.delete();
    }
    assert_eq!(target_mock.calls(), 0, "the secret was not forwarded");
}

#[tokio::test]
#[tracing_test::traced_test]
async fn a_malformed_response_log_carries_no_credential_or_body() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/token");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"access_token":"token-SENTINEL","token_type":"Bearer""#);
    });
    let endpoint = url::Url::parse(&server.url("/token")).expect("endpoint");
    let request = make_request("svc", "secret-SENTINEL");

    let result = token_client(default_retry_policy_config())
        .post_client_credentials(&endpoint, &request, "")
        .await;

    assert!(
        matches!(result, Err(AuthNError::TokenResponseParseFailed)),
        "{result:?}"
    );
    assert!(logs_contain("malformed response"));
    assert!(!logs_contain("SENTINEL"));
    assert!(!logs_contain("EOF"), "no parser text");
    assert!(!format!("{result:?}").contains("SENTINEL"));
}

#[tokio::test]
async fn an_oversized_body_is_a_parse_failure() {
    let big = format!(
        r#"{{"access_token":"{}","token_type":"Bearer"}}"#,
        "a".repeat(crate::infra::idp_http::HTTP_RESPONSE_BODY_SIZE_LIMIT_BYTES)
    );
    let (result, _) = answer_to(200, &big).await;
    assert!(
        matches!(result, Err(AuthNError::TokenResponseParseFailed)),
        "{result:?}"
    );
}

#[tokio::test]
async fn scopes_are_sent_space_separated() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST)
            .path("/token")
            .form_urlencoded_tuple("scope", "a b");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"access_token":"tok","token_type":"Bearer"}"#);
    });
    let endpoint = url::Url::parse(&server.url("/token")).expect("endpoint");
    let request =
        make_request("svc", "secret").with_scopes(Some(ScopeSet::new(["b", "a"]).expect("scopes")));
    let scopes = request
        .scopes
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();

    let result = token_client(default_retry_policy_config())
        .post_client_credentials(&endpoint, &request, &scopes)
        .await;

    assert!(
        matches!(result, Ok(TokenEndpointAnswer::Issued(_))),
        "{result:?}"
    );
    mock.assert();
}

fn no_backoff_retries(max_retries: u32) -> RetryPolicyConfig {
    RetryPolicyConfig {
        max_retries,
        backoff_base_ms: 1,
        backoff_factor: 1,
        max_backoff: std::time::Duration::from_millis(1),
        jitter: false,
    }
}

#[tokio::test]
async fn token_post_lost_after_sending_is_not_sent_again() -> anyhow::Result<()> {
    let endpoint = crate::infra::retry::raw_endpoint::spawn(b"HTTP/1.1 not-a-status\r\n\r\n").await;
    let client = crate::infra::idp_http::IdpHttpClient::insecure_for_tests();
    let discovery = make_discovery(client.clone());
    let config = make_s2s_config("https://s2s.example.com");
    let tc = TokenClient::new(client, discovery, config, no_backoff_retries(3));
    let endpoint_url = url::Url::parse(&format!("http://{}/token", endpoint.addr))?;
    let request = make_request("svc", "secret");
    let scopes = "";

    let result = tc
        .post_client_credentials(&endpoint_url, &request, scopes)
        .await;

    assert_eq!(result.unwrap_err(), AuthNError::IdpUnreachable, "");
    assert_eq!(endpoint.connections(), 1, "the token POST was sent again");
    Ok(())
}

#[tokio::test]
async fn token_body_stall_is_an_idp_failure() -> anyhow::Result<()> {
    let endpoint = crate::infra::retry::raw_endpoint::spawn(
        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{",
    )
    .await;
    let client = crate::infra::idp_http::IdpHttpClient::insecure_for_tests_with_timeout(
        std::time::Duration::from_millis(300),
    );
    let discovery = make_discovery(client.clone());
    let config = make_s2s_config("https://s2s.example.com");
    let tc = TokenClient::new(client, discovery, config, no_backoff_retries(0));
    let endpoint_url = url::Url::parse(&format!("http://{}/token", endpoint.addr))?;
    let request = make_request("svc", "secret");
    let scopes = "";

    let result = tc
        .post_client_credentials(&endpoint_url, &request, scopes)
        .await;

    assert_eq!(result.unwrap_err(), AuthNError::IdpUnreachable, "");
    Ok(())
}
