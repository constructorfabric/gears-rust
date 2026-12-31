//! Both SDK clients need the typed transport failure before the default
//! contract conversion folds timeouts and gateway errors into `Internal`.
//! Use the generated HTTP binding and the same unary runtime as the macro.
//! See <https://github.com/constructorfabric/gears-rust/issues/6705> and
//! <https://github.com/constructorfabric/gears-rust/pull/6706>. `AuthN` still
//! needs to distinguish a local timeout from an unrecognized proxy 502/504.

use std::sync::LazyLock;

use serde::{Serialize, de::DeserializeOwned};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::ir::binding::HttpBindingIr;
use toolkit_contract::runtime::client::{build_default_http_client, send_unary, with_json_body};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::http::{attach_internal_token, build_request_url};
use toolkit_contract::runtime::transport_error::TransportError;
use tracing::Instrument;

use super::{deadline_exceeded, normalize};
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest,
};

static BINDING: LazyLock<HttpBindingIr> =
    LazyLock::new(crate::auth_n_resolver_api_rest_http_binding);
const SERVICE: &str = "AuthNResolverApiRest";

// Keep the generated client's per-operation span names and attributes.
macro_rules! post {
    ($client:expr, $operation:literal, $req:expr) => {{
        let span = tracing::info_span!(
            concat!("AuthNResolverApiRest.", $operation),
            otel.kind = "client",
            rpc.system = "rest",
            rpc.service = SERVICE,
            rpc.method = $operation,
            http.method = "POST",
            http.route = tracing::field::Empty,
            error = tracing::field::Empty,
        );
        $client.post($operation, $req, span)
    }};
}

pub(super) struct Transport {
    http: toolkit_http::HttpClient,
    config: ClientConfig,
}

impl Transport {
    pub(super) fn new(config: ClientConfig) -> Result<Self, toolkit_http::HttpError> {
        // Both AuthN operations carry credentials, including client secrets.
        // `AuthNResolverApiRestResolvingClient::REQUIRES_TLS_BY_DEFAULT` tells
        // the start-up check about this call.
        let config = config.with_tls_required_by_default();
        let http = build_default_http_client(SERVICE, &config)?;
        Ok(Self { http, config })
    }

    pub(super) async fn authenticate(
        &self,
        req: &AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        post!(self, "authenticate", req).await.map_err(map_error)
    }

    pub(super) async fn exchange_client_credentials(
        &self,
        req: &ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        post!(self, "exchange_client_credentials", req)
            .await
            .map_err(map_error)
    }

    // Both operations are single-attempt, platform-authenticated JSON POSTs.
    // The workload credential is resolved per call, independently of the body.
    async fn post<R: DeserializeOwned>(
        &self,
        operation: &'static str,
        body: &impl Serialize,
        span: tracing::Span,
    ) -> Result<R, TransportError> {
        let method = BINDING.find_method(operation).ok_or_else(|| {
            TransportError::UrlBuild(format!("missing AuthN REST binding for {operation}"))
        })?;
        let url = build_request_url(
            &self.config.base_url,
            &BINDING.base_path,
            method,
            &serde_json::Value::Null,
            None,
        )?;
        span.record("http.route", method.path_template.as_str());
        let result = send_unary(
            || {
                let request = attach_internal_token(
                    self.http.post(&url),
                    self.config.internal_token_provider.as_ref(),
                    operation,
                );
                with_json_body(request, body)
            },
            Some(self.config.timeout),
        )
        .instrument(span.clone())
        .await;
        if result.is_err() {
            span.record("error", true);
        }
        result
    }
}

/// A gateway's timeout says the resolver is unavailable. Only the local
/// transport timer identifies our own missed deadline.
pub(super) fn map_error(err: TransportError) -> CanonicalError {
    let canonical = match err {
        TransportError::Timeout(_) => return deadline_exceeded(),
        TransportError::HttpStatus {
            status: 502 | 504, ..
        } => CanonicalError::service_unavailable().create(),
        TransportError::Problem { problem, .. } if matches!(problem.status, Some(502 | 504)) => {
            CanonicalError::try_from(*problem)
                .unwrap_or_else(|_| CanonicalError::service_unavailable().create())
        }
        other => CanonicalError::from(other),
    };
    normalize(&canonical)
}
