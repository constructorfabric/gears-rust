//! One call to the resolver. It uses the generated HTTP binding and the unary
//! runtime of the generated clients, but it sees the typed failure of the
//! transport: the default conversion makes an internal error of a `502`, and it
//! keeps text of the peer.

use std::sync::{Arc, LazyLock};

use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use serde::de::DeserializeOwned;
use toolkit::telemetry::ThrottledLog;
use toolkit_canonical_errors::{CanonicalError, Problem, resource_error};
use toolkit_contract::ir::binding::HttpBindingIr;
use toolkit_contract::runtime::breaker::install_http_breaker;
use toolkit_contract::runtime::client::{send_unary, with_json_body};
use toolkit_contract::runtime::config::{ClientConfig, CredentialState, InternalTokenProvider};
use toolkit_contract::runtime::http::build_request_url;
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_http::{HttpClient, HttpError, RateLimitConfig, ResponseBody, TransportSecurity};
use toolkit_security::SecurityContext;
use tower::ServiceExt as _;
use tracing::Instrument;

use crate::directory::no_viewer;

/// One contract with its routes.
pub(super) struct Contract {
    /// The name of the projection, for the spans.
    service: &'static str,
    binding: LazyLock<HttpBindingIr>,
}

/// `IdentityResolverApi`.
pub(super) static RESOLVER: Contract = Contract {
    service: "IdentityResolverApiRest",
    binding: LazyLock::new(crate::identity_resolver_api_rest_http_binding),
};

/// `IdentityDirectoryApi`.
pub(super) static DIRECTORY: Contract = Contract {
    service: "IdentityDirectoryApiRest",
    binding: LazyLock::new(crate::identity_directory_api_rest_http_binding),
};

/// What a call presents to the resolver: always one of the two, never both, and never
/// none.
pub(super) enum Credential<'a> {
    /// The credential of this process, on the platform plane.
    Workload(SecretString),
    /// The bearer of the viewer, on the tenant plane.
    Viewer(&'a SecretString),
}

impl<'a> Credential<'a> {
    /// The bearer of the viewer `ctx`. Without one nothing is sent: the credential of
    /// this process does not stand in for it.
    pub(super) fn of_viewer(ctx: &'a SecurityContext) -> Result<Self, CanonicalError> {
        let bearer = ctx.bearer_token().filter(|bearer| is_there(bearer));
        bearer.map(Self::Viewer).ok_or_else(no_viewer)
    }
}

/// An empty credential is none.
fn is_there(credential: &SecretString) -> bool {
    !credential.expose_secret().is_empty()
}

pub(super) struct Transport {
    contract: &'static Contract,
    http: HttpClient,
    config: ClientConfig,
    /// The limit of the warning about a missing credential. All endpoints of a client
    /// share it.
    no_credential: Arc<ThrottledLog>,
}

/// The HTTP client for one endpoint. It is the default one of the toolkit, but it follows
/// no redirect. The toolkit has no setting for that, so its construction is repeated
/// here.
///
/// A resolver never redirects. A redirect would take the credential and the ids to
/// another address, make a `GET` of a `POST`, and put the `Location` of the peer into the
/// log.
#[cfg_attr(
    not(feature = "otel"),
    expect(unused_variables, reason = "`service` is the name in the metrics")
)]
fn http_client(service: &'static str, config: &ClientConfig) -> Result<HttpClient, HttpError> {
    config.check_tls_scheme().map_err(|reason| {
        let scheme = config.base_url.split_once("://");
        HttpError::InvalidScheme {
            scheme: scheme.map_or_else(String::new, |(scheme, _)| scheme.to_owned()),
            reason,
        }
    })?;
    let security = if config.require_tls {
        TransportSecurity::TlsOnly
    } else {
        TransportSecurity::AllowInsecureHttp
    };
    let limit = config.max_concurrent_requests;
    let limit = limit.map(|max_concurrent_requests| RateLimitConfig {
        max_concurrent_requests,
    });
    let builder = HttpClient::builder()
        // `send_unary` reads the body of each `2xx`, and only a `200` is an answer. Any
        // other one loses its body here, and no answer can be read from an empty one. This
        // is the outermost layer of an attempt: the circuit breaker, the timer and the
        // metric see the response as it is.
        .with_auth_layer(|attempt| {
            let answers_only = attempt.map_response(|response| {
                if response.status().is_success() && response.status() != 200 {
                    response.map(|_| ResponseBody::default())
                } else {
                    response
                }
            });
            answers_only.boxed_clone()
        })
        .no_redirects()
        .retry(None)
        .transport(security)
        .timeout(config.timeout)
        .pool_max_idle_per_host(config.pool_max_idle_per_host)
        .pool_idle_timeout(config.pool_idle_timeout)
        .concurrency_limit(limit);
    let builder = install_http_breaker(builder, config).with_otel();
    #[cfg(feature = "otel")]
    let builder = builder.with_metrics(service);
    builder.build()
}

impl Transport {
    pub(super) fn new(
        contract: &'static Contract,
        config: ClientConfig,
        no_credential: Arc<ThrottledLog>,
    ) -> Result<Self, HttpError> {
        let config = config.with_tls_required_by_default();
        let http = http_client(contract.service, &config)?;
        Ok(Self {
            contract,
            http,
            config,
            no_credential,
        })
    }

    /// The credential of this process as it is now. Without one nothing is sent: the
    /// request would show the ids to whoever is at the address, and the resolver never
    /// answers it.
    pub(super) fn workload(&self) -> Result<Credential<'static>, CanonicalError> {
        let provider = self.config.internal_token_provider.as_ref();
        let (reason, error) = match provider.map(InternalTokenProvider::current) {
            Some(CredentialState::Available(token)) if is_there(&token) => {
                return Ok(Credential::Workload(token));
            }
            None | Some(CredentialState::NotConfigured) => (
                "none is configured".into(),
                CanonicalError::unauthenticated()
                    .with_reason("IDENTITY_RESOLVER_NO_WORKLOAD_CREDENTIAL")
                    .create(),
            ),
            Some(CredentialState::Available(_)) => ("it is empty".into(), no_credential_now()),
            Some(CredentialState::Unavailable(reason)) => (reason, no_credential_now()),
        };
        if self.no_credential.should_log() {
            tracing::warn!(
                %reason,
                "no call to the identity resolver is sent: this process has no workload \
                 credential"
            );
        }
        Err(error)
    }

    /// Sends one call and reads its answer. A failure is a documented category.
    pub(super) async fn call<R: DeserializeOwned>(
        &self,
        operation: &'static str,
        credential: Credential<'_>,
        body: &impl Serialize,
    ) -> Result<R, CanonicalError> {
        let service = self.contract.service;
        let span = tracing::info_span!(
            "IdentityResolverCall",
            otel.name = format!("{service}.{operation}"),
            otel.kind = "client",
            rpc.system = "rest",
            rpc.service = service,
            rpc.method = operation,
            http.method = "POST",
            http.route = tracing::field::Empty,
            error = tracing::field::Empty,
        );
        let sent = self.send(operation, credential, body, &span);
        sent.instrument(span.clone()).await.map_err(|err| {
            span.record("error", true);
            map_error(err)
        })
    }

    async fn send<R: DeserializeOwned>(
        &self,
        operation: &'static str,
        credential: Credential<'_>,
        body: &impl Serialize,
        span: &tracing::Span,
    ) -> Result<R, TransportError> {
        let binding = &self.contract.binding;
        let method = binding
            .find_method(operation)
            .ok_or_else(|| TransportError::UrlBuild(format!("no REST binding for {operation}")))?;
        let url = build_request_url(
            &self.config.base_url,
            &binding.base_path,
            method,
            &serde_json::Value::Null,
            None,
        )?;
        span.record("http.route", method.path_template.as_str());
        let build = || {
            let request = self.http.post(&url);
            let request = match &credential {
                Credential::Workload(token) => request.internal_token_auth(token),
                Credential::Viewer(bearer) => request.bearer_auth(bearer.expose_secret()),
            };
            with_json_body(request, body)
        };
        send_unary(build, Some(self.config.timeout)).await
    }
}

/// Error scope of a failed call, as a consumer sees it.
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.request.v1~"))]
struct IdentityResolverCall;

/// The error for an answer that cannot be handed out.
pub(super) fn internal() -> CanonicalError {
    CanonicalError::internal("the identity resolver call failed").create()
}

fn unavailable(retry_after_seconds: Option<u64>) -> CanonicalError {
    let unavailable =
        CanonicalError::service_unavailable().with_detail("the identity resolver is unavailable");
    match retry_after_seconds {
        Some(seconds) => unavailable.with_retry_after_seconds(seconds).create(),
        None => unavailable.create(),
    }
}

/// The error while the source of the workload credential gives none.
fn no_credential_now() -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_detail("the workload credential of this process is not available")
        .create()
}

/// The error of a call that failed: a documented category with a fixed text.
/// Only the hint when to retry comes from the peer.
///
/// The contracts have no `NotFound`. So a `404` says that nothing serves the route at
/// this address, and not that a user or a group is unknown.
pub(super) fn map_error(err: TransportError) -> CanonicalError {
    let hint = err.retry_after().map(|wait| wait.as_secs().max(1));
    match err {
        // Our own timer. A `504` is the one of a gateway.
        TransportError::Timeout(_) => {
            IdentityResolverCall::deadline_exceeded("the identity resolver did not answer in time")
                .create()
        }
        TransportError::HttpStatus { status, .. } => by_status(status, None, hint),
        TransportError::Problem { problem, .. } => {
            let status = problem.status.unwrap_or(500);
            by_status(status, Some(*problem), hint)
        }
        // Nothing came back, or a success that cannot be read.
        other => by_category(&CanonicalError::from(other), hint),
    }
}

/// The error for the status `status`, with the body if the toolkit reads it as a problem
/// document. A problem of the platform says its category itself, and `status` is its own
/// one. For any other body it is the status of the response.
fn by_status(status: u16, problem: Option<Problem>, hint: Option<u64>) -> CanonicalError {
    let is_problem = problem.is_some();
    match status {
        // No resolver behind this address, or one that does not serve this route. A
        // resolver never redirects.
        300..=399 | 404 | 405 | 502 | 504 => return unavailable(hint),
        _ => {}
    }
    if let Some(Ok(err)) = problem.map(CanonicalError::try_from) {
        return by_category(&err, hint);
    }
    match status {
        // Without a problem it is the page of a server that has not read the request as
        // one for the resolver.
        400 | 413 | 415 | 422 if is_problem => invalid(),
        401 => unauthenticated(),
        403 => denied(),
        429 | 503 => unavailable(hint),
        _ => internal(),
    }
}

/// The error with the category of `err`, and nothing else of it but the hint.
fn by_category(err: &CanonicalError, hint: Option<u64>) -> CanonicalError {
    match err {
        CanonicalError::InvalidArgument { .. } => invalid(),
        CanonicalError::Unauthenticated { .. } => unauthenticated(),
        CanonicalError::PermissionDenied { .. } => denied(),
        CanonicalError::ServiceUnavailable { .. } | CanonicalError::ResourceExhausted { .. } => {
            unavailable(err.retry_after_seconds().or(hint))
        }
        // An answer that cannot be read is one of these.
        _ => internal(),
    }
}

fn invalid() -> CanonicalError {
    IdentityResolverCall::invalid_argument()
        .with_constraint("the identity resolver refused the request as invalid")
        .create()
}

fn unauthenticated() -> CanonicalError {
    CanonicalError::unauthenticated()
        .with_reason("IDENTITY_RESOLVER_CALL_UNAUTHENTICATED")
        .create()
}

fn denied() -> CanonicalError {
    IdentityResolverCall::permission_denied()
        .with_reason("IDENTITY_RESOLVER_CALL_DENIED")
        .create()
}
