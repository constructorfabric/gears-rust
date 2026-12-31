//! Another gear's auth plugin through the whole gateway (ADR-0024): which
//! secrets it gets, whose ids it may use, what stops the request and what
//! errors and logs show.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use http::{Method, StatusCode};
use oagw_sdk::plugin::{
    AuthContext, AuthPlugin, ConfigViolation, CredentialErrorKind, CredentialKey, PluginError,
    QueryChange, SigningContext, SigningOutput,
};
use oagw_sdk::{
    AuthConfig, Body, CreateRouteRequest, CreateUpstreamRequest, Endpoint, HTTP_PROTOCOL_ID,
    HttpMatch, HttpMethod, MatchRules, PathSuffixMode, Scheme, Server, SharingMode,
    UpdateUpstreamRequest,
};
use serde_json::{Value, json};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_gts::gts_id;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::HubAuthPlugins;
use crate::config::TokenCacheConfig;
use crate::domain::gts_helpers::{
    APIKEY_AUTH_PLUGIN_ID, BEARER_AUTH_PLUGIN_ID, NOOP_AUTH_PLUGIN_ID,
};
use crate::domain::ssrf::SsrfGuard;
use crate::infra::plugin::AuthPluginRegistry;
use crate::infra::plugin::log_capture::Logs;
use crate::infra::proxy::credstore_spy::{CredStoreSpy, SpySecret};
use crate::test_support::{AppHarness, MockBody, MockGuard, MockResponse};

const PLUGIN: &str = gts_id!("cf.core.oagw.auth_plugin.v1~acme.auth.oagw.scripted.v1");
const API: &str = "/v1/data";
const ALIAS: &str = "external-auth";
const TOKEN_REF: &str = "hidden-ref-token";
const OTHER_REF: &str = "hidden-ref-other";
const TOKEN: &str = "s3cr3t-token";
const OTHER: &str = "s3cr3t-other";
/// None of these may show in a log line or an error.
const LEAKS: [&str; 4] = [TOKEN, OTHER, TOKEN_REF, OTHER_REF];

/// Declared by [`Scripted`].
const TOKEN_KEY: CredentialKey = CredentialKey::new("auth.config.token_ref");
/// In the config, but not declared.
const OTHER_KEY: CredentialKey = CredentialKey::new("auth.config.other_ref");

/// What a phase of [`Scripted`] does.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// Set `authorization` to the declared secret.
    Token,
    /// Read a secret the plugin did not declare.
    Undeclared,
    /// Set this header, twice when `true`.
    Header(&'static str, &'static str, bool),
    /// Read the declared secret, then return without setting anything.
    Nothing,
    Fail(fn() -> PluginError),
    /// Panic with the secret in the payload.
    Panic,
    /// Read the secret, then never return.
    Hang,
}

/// A plugin another gear could supply, running a scripted step per phase.
struct Scripted {
    authenticate: Step,
    sign: Option<Step>,
    calls: AtomicUsize,
}

impl Scripted {
    fn authenticating(step: Step) -> Arc<Self> {
        Self::new(step, None)
    }

    fn signing(step: Step) -> Arc<Self> {
        Self::new(Step::Nothing, Some(step))
    }

    fn new(authenticate: Step, sign: Option<Step>) -> Arc<Self> {
        Arc::new(Self {
            authenticate,
            sign,
            calls: AtomicUsize::new(0),
        })
    }
}

/// Run `$step` over a context of either phase; the headers to set.
macro_rules! run {
    ($step:expr, $ctx:expr) => {{
        let secret = match $step {
            Step::Undeclared => $ctx.credential(OTHER_KEY).await?,
            _ => $ctx.credential(TOKEN_KEY).await?,
        };
        let secret = String::from_utf8_lossy(secret.as_bytes()).into_owned();
        match $step {
            Step::Token | Step::Undeclared => {
                vec![("authorization".to_owned(), format!("Bearer {secret}"))]
            }
            Step::Header(name, value, twice) => {
                vec![(name.to_owned(), value.to_owned()); if twice { 2 } else { 1 }]
            }
            Step::Nothing => vec![],
            Step::Fail(error) => return Err(error()),
            Step::Panic => panic!("failed on {secret}"),
            Step::Hang => std::future::pending().await,
        }
    }};
}

#[async_trait]
impl AuthPlugin for Scripted {
    fn credential_keys(&self) -> &'static [CredentialKey] {
        &[TOKEN_KEY]
    }

    fn validate_config(&self, config: &HashMap<String, String>) -> Result<(), ConfigViolation> {
        assert!(!config.contains_key("panic"), "plugin bug");
        if config.contains_key("token_ref") {
            Ok(())
        } else {
            Err(ConfigViolation::new(TOKEN_KEY.field(), "required"))
        }
    }

    async fn authenticate(&self, ctx: &mut AuthContext<'_>) -> Result<(), PluginError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        for (name, value) in run!(self.authenticate, ctx) {
            ctx.set_header(name, value);
        }
        Ok(())
    }

    fn signs(&self) -> bool {
        self.sign.is_some()
    }

    async fn sign(&self, ctx: &SigningContext<'_>) -> Result<SigningOutput, PluginError> {
        let step = self.sign.expect("not called without a signing phase");
        let mut output = SigningOutput::default();
        for (name, value) in run!(step, ctx) {
            output = output.with_header(name, value);
        }
        Ok(output)
    }
}

struct Fx {
    h: AppHarness,
    store: Arc<CredStoreSpy>,
    guard: MockGuard,
}

impl Fx {
    /// A gateway where another gear bound `plugin`, and an upstream using it.
    async fn new(plugin: Arc<dyn AuthPlugin>) -> Self {
        Self::with_timeout(plugin, None).await
    }

    async fn with_timeout(plugin: Arc<dyn AuthPlugin>, timeout: Option<Duration>) -> Self {
        let fx = Self::bare(Some((PLUGIN, plugin)), timeout).await;
        fx.upstream(PLUGIN, &config()).await.unwrap();
        fx
    }

    async fn bare(plugin: Option<(&str, Arc<dyn AuthPlugin>)>, timeout: Option<Duration>) -> Self {
        let store = Arc::new(CredStoreSpy::with_entries(vec![
            SpySecret::new(TOKEN_REF, TOKEN),
            SpySecret::new(OTHER_REF, OTHER),
        ]));
        let mut builder = AppHarness::builder().with_credstore(store.clone());
        if let Some((id, plugin)) = plugin {
            builder = builder.with_external_auth_plugin(id, plugin);
        }
        if let Some(timeout) = timeout {
            builder = builder.with_request_timeout(timeout);
        }
        let h = builder.build().await;
        let mut guard = MockGuard::new();
        guard.mock(
            "GET",
            API,
            MockResponse {
                status: 200,
                headers: vec![],
                body: MockBody::Json(json!({"ok": true})),
            },
        );
        Self { h, store, guard }
    }

    fn server(&self) -> Server {
        Server {
            endpoints: vec![Endpoint {
                scheme: Scheme::Http,
                host: "127.0.0.1".into(),
                port: self.h.mock_port(),
            }],
        }
    }

    /// Create the upstream, with a route when it is accepted.
    async fn upstream(
        &self,
        plugin: &str,
        config: &[(&str, &str)],
    ) -> Result<Uuid, CanonicalError> {
        let ctx = self.h.security_context().clone();
        let upstream = self
            .h
            .facade()
            .create_upstream(
                ctx.clone(),
                CreateUpstreamRequest::builder(self.server(), HTTP_PROTOCOL_ID)
                    .alias(ALIAS)
                    .auth(auth(plugin, config))
                    .build(),
            )
            .await?;
        let rules = MatchRules {
            http: Some(HttpMatch {
                methods: vec![HttpMethod::Get],
                path: self.guard.path(API),
                query_allowlist: vec![],
                path_suffix_mode: PathSuffixMode::Disabled,
            }),
            grpc: None,
        };
        self.h
            .facade()
            .create_route(ctx, CreateRouteRequest::builder(upstream.id, rules).build())
            .await?;
        Ok(upstream.id)
    }

    async fn get(&self) -> Result<StatusCode, CanonicalError> {
        self.get_as(self.h.security_context().clone()).await
    }

    async fn get_as(&self, ctx: SecurityContext) -> Result<StatusCode, CanonicalError> {
        let request = http::Request::builder()
            .method(Method::GET)
            .uri(format!("/{ALIAS}{}", self.guard.path(API)))
            .header(http::header::AUTHORIZATION, "Bearer client-token")
            .body(Body::Empty)
            .unwrap();
        let response = self.h.facade().proxy_request(ctx, request).await?;
        Ok(response.status())
    }

    /// The `Authorization` lines of each request the upstream received.
    async fn received(&self) -> Vec<Vec<String>> {
        let line =
            |(k, v): &(String, String)| k.eq_ignore_ascii_case("authorization").then(|| v.clone());
        let recorded = self.guard.recorded_requests().await;
        recorded
            .iter()
            .map(|r| r.headers.iter().filter_map(line).collect())
            .collect()
    }
}

fn config() -> [(&'static str, &'static str); 2] {
    [
        ("token_ref", "cred://hidden-ref-token"),
        ("other_ref", "cred://hidden-ref-other"),
    ]
}

fn auth(plugin: &str, config: &[(&str, &str)]) -> AuthConfig {
    AuthConfig {
        plugin_type: plugin.into(),
        sharing: SharingMode::Private,
        config: Some(
            config
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        ),
    }
}

/// The problem the caller gets.
fn problem(err: &CanonicalError) -> Value {
    let problem = serde_json::to_value(Problem::from(err.clone())).unwrap();
    for leak in LEAKS {
        assert!(!problem.to_string().contains(leak), "{problem}");
    }
    problem
}

/// Its status and `context.reason`.
fn outcome(err: &CanonicalError) -> (u16, String) {
    let reason = problem(err)["context"]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    (err.status_code(), reason)
}

fn both(step: Step) -> [Arc<Scripted>; 2] {
    [Scripted::authenticating(step), Scripted::signing(step)]
}

/// Each phase gets the declared secret, read as the caller, and its header
/// replaces the client's own. No log line shows the secret or a reference.
#[tokio::test]
async fn either_phase_authenticates_with_the_declared_secret() {
    let (logs, _guard) = Logs::capture();
    for plugin in both(Step::Token) {
        let fx = Fx::new(plugin).await;
        fx.store.clear_gets();

        assert_eq!(fx.get().await.unwrap(), StatusCode::OK);

        assert_eq!(fx.received().await, [["Bearer s3cr3t-token"]]);
        let caller = fx.h.security_context();
        for read in fx.store.gets() {
            assert_eq!(read.reference, TOKEN_REF);
            assert_eq!(read.ctx.subject_tenant_id(), caller.subject_tenant_id());
            assert_eq!(read.ctx.subject_id(), caller.subject_id());
        }
    }
    let logs = logs.take();
    assert!(logs.contains("executing auth plugin"));
    for leak in LEAKS {
        assert!(!logs.contains(leak), "a log line shows {leak:?}");
    }
}

/// A key the plugin did not declare is refused before the store is asked,
/// though the config holds a readable reference under it.
#[tokio::test]
async fn an_undeclared_secret_is_never_read() {
    for plugin in both(Step::Undeclared) {
        let fx = Fx::new(plugin).await;
        fx.store.clear_gets();

        let err = fx.get().await.unwrap_err();

        assert_eq!(outcome(&err).0, 500);
        let gets = fx.store.gets();
        assert!(gets.iter().all(|r| r.reference != OTHER_REF), "{gets:?}");
        assert!(fx.received().await.is_empty());
    }
}

/// A caller that cannot read the secret gets 401, not the owner's secret.
#[tokio::test]
async fn secrets_are_read_as_the_caller() {
    for plugin in both(Step::Token) {
        let fx = Fx::bare(Some((PLUGIN, plugin)), None).await;
        let owner = fx.h.security_context();
        let (tenant, subject) = (owner.subject_tenant_id(), owner.subject_id());
        let private = "hidden-ref-private";
        fx.store
            .add_secret(SpySecret::new(private, "own").private_to(subject));
        fx.upstream(PLUGIN, &[("token_ref", "cred://hidden-ref-private")])
            .await
            .unwrap();
        assert_eq!(fx.get().await.unwrap(), StatusCode::OK);

        let other = SecurityContext::builder()
            .subject_tenant_id(tenant)
            .subject_id(Uuid::new_v4())
            .build()
            .unwrap();
        let err = fx.get_as(other).await.unwrap_err();

        assert_eq!(outcome(&err), (401, "AUTH_CREDENTIAL_NOT_FOUND".into()));
        assert_eq!(fx.received().await.len(), 1);
    }
}

/// Every failure of the plugin, in either phase, stops the request with a
/// problem, and nothing is sent. The log and the problem show no secret,
/// also when the panic payload quotes one.
#[tokio::test]
async fn a_failing_plugin_stops_the_request() {
    let (logs, _guard) = Logs::capture();
    let failed = || (401, "AUTH_PLUGIN_FAILED".to_owned());
    let internal = || (401, "AUTH_PLUGIN_INTERNAL".to_owned());
    for (step, expected) in [
        (Step::Panic, internal()),
        (Step::Nothing, internal()),
        (Step::Header("authorization", "", false), internal()),
        (Step::Header("authorization", " ", false), internal()),
        (Step::Fail(|| PluginError::Internal("bug")), internal()),
        (Step::Fail(|| PluginError::Rejected("denied")), failed()),
        (
            Step::Fail(|| PluginError::TokenEndpointUnavailable("down")),
            (503, "IDENTITY_PROVIDER_UNAVAILABLE".to_owned()),
        ),
        (
            Step::Fail(|| PluginError::InvalidTokenResponse("no token")),
            (502, String::new()),
        ),
        (
            Step::Fail(|| PluginError::InvalidConfig("no host")),
            (500, String::new()),
        ),
        (
            Step::Fail(|| PluginError::InvalidRequest {
                field: "path",
                detail: "not a registry path",
            }),
            (400, String::new()),
        ),
    ] {
        for plugin in both(step) {
            let fx = Fx::new(plugin).await;

            let err = fx.get().await.unwrap_err();

            let (status, reason) = outcome(&err);
            assert_eq!(status, expected.0, "{step:?}: {err:?}");
            if !expected.1.is_empty() {
                assert_eq!(reason, expected.1, "{step:?}");
            }
            assert!(fx.received().await.is_empty(), "{step:?}: sent");
        }
    }
    let logs = logs.take();
    assert!(logs.contains("the auth plugin panicked"));
    for leak in LEAKS {
        assert!(!logs.contains(leak), "a log line shows {leak:?}");
    }
}

/// A plugin that never returns is cut off at the request deadline in either
/// phase.
#[tokio::test]
async fn a_hanging_plugin_ends_at_the_request_deadline() {
    let timeout = Duration::from_millis(300);
    for plugin in both(Step::Hang) {
        let fx = Fx::with_timeout(plugin, Some(timeout)).await;

        let err = fx.get().await.unwrap_err();

        assert_eq!(outcome(&err).0, 504, "{err:?}");
        assert!(fx.received().await.is_empty());
    }
}

/// A store that does not answer `authenticate` is 503 under its own reason;
/// in the signing phase it is a plain timeout (ADR-0023). As for the
/// built-ins.
#[tokio::test]
async fn a_stalled_store_is_named() {
    struct ReadsInSign;
    #[async_trait]
    impl AuthPlugin for ReadsInSign {
        fn credential_keys(&self) -> &'static [CredentialKey] {
            &[TOKEN_KEY]
        }
        async fn authenticate(&self, _: &mut AuthContext<'_>) -> Result<(), PluginError> {
            Ok(())
        }
        fn signs(&self) -> bool {
            true
        }
        async fn sign(&self, ctx: &SigningContext<'_>) -> Result<SigningOutput, PluginError> {
            let secret = ctx.credential(TOKEN_KEY).await?;
            Ok(SigningOutput::default().with_header("authorization", secret.as_bytes()))
        }
    }
    let authenticating: Arc<dyn AuthPlugin> = Scripted::authenticating(Step::Token);
    for (plugin, expected) in [
        (authenticating, (503, "CREDENTIAL_STORE_UNAVAILABLE")),
        (Arc::new(ReadsInSign), (504, "REQUEST_NOT_SENT")),
    ] {
        let fx = Fx::with_timeout(plugin, Some(Duration::from_millis(300))).await;
        fx.store.set_stalled(true);

        let err = fx.get().await.unwrap_err();

        assert_eq!(outcome(&err), (expected.0, expected.1.into()));
        assert!(fx.received().await.is_empty());
    }
}

/// Neither phase can set a header the gateway or the engine owns, a name or
/// value that is not valid in a header, or the same name twice.
#[tokio::test]
async fn forbidden_headers_stop_the_request() {
    for (name, value, twice) in [
        ("Host", "elsewhere", false),
        ("x-oagw-target-host", "elsewhere", false),
        ("X-Forwarded-For", "10.0.0.1", false),
        ("connection", "close", false),
        ("content-length", "0", false),
        ("transfer-encoding", "chunked", false),
        ("bad name", "v", false),
        ("x-key", "a\r\nx-injected: 1", false),
        ("x-key", "v", true),
    ] {
        for plugin in both(Step::Header(name, value, twice)) {
            let fx = Fx::new(plugin).await;
            let err = fx.get().await.expect_err(name);
            assert!(outcome(&err).0 >= 400, "{name}: {err:?}");
            assert!(fx.received().await.is_empty(), "{name}: sent");
        }
    }
}

/// A plugin another gear bound under a built-in's id is not used, by
/// requests or by writes, and OAGW refuses to start with one.
#[tokio::test]
async fn a_builtin_id_cannot_be_shadowed() {
    let foreign = Scripted::authenticating(Step::Token);
    let fx = Fx::bare(Some((NOOP_AUTH_PLUGIN_ID, foreign.clone())), None).await;
    // `Scripted` would refuse this config.
    fx.upstream(NOOP_AUTH_PLUGIN_ID, &[]).await.unwrap();
    assert_eq!(fx.get().await.unwrap(), StatusCode::OK);
    assert_eq!(foreign.calls.load(Ordering::Relaxed), 0);

    // In the catalog without an implementation: still the gateway's.
    let fx = Fx::bare(Some((BEARER_AUTH_PLUGIN_ID, foreign.clone())), None).await;
    let err = fx
        .upstream(BEARER_AUTH_PLUGIN_ID, &config())
        .await
        .unwrap_err();
    assert_eq!(outcome(&err).0, 400, "{err:?}");

    for id in [APIKEY_AUTH_PLUGIN_ID, BEARER_AUTH_PLUGIN_ID] {
        let hub = ClientHub::new();
        HubAuthPlugins::ensure_builtin_ids_are_free(&hub).unwrap();
        hub.register_scoped::<dyn AuthPlugin>(ClientScope::gts_id(PLUGIN), foreign.clone());
        HubAuthPlugins::ensure_builtin_ids_are_free(&hub).unwrap();
        hub.register_scoped::<dyn AuthPlugin>(ClientScope::gts_id(id), foreign.clone());
        let err = HubAuthPlugins::ensure_builtin_ids_are_free(&hub).unwrap_err();
        assert!(err.to_string().contains(id), "{err}");
    }
}

/// Create and update check the config through the registered plugin: its own
/// rules, the form of each declared reference and that the caller can read
/// it. A plugin nobody registered is not implemented.
#[tokio::test]
async fn writes_are_checked_by_the_registered_plugin() {
    let plugin = Scripted::authenticating(Step::Token);
    let fx = Fx::bare(Some((PLUGIN, plugin)), None).await;
    let id = fx.upstream(PLUGIN, &config()).await.unwrap();
    let ctx = fx.h.security_context().clone();

    let unknown = gts_id!("cf.core.oagw.auth_plugin.v1~acme.auth.oagw.unknown.v1");
    for (plugin, config, status, field) in [
        (unknown, vec![], 400, "auth.type"),
        (PLUGIN, vec![], 400, "auth.config.token_ref"),
        (
            PLUGIN,
            vec![("token_ref", "cred://not/one")],
            400,
            "auth.config.token_ref",
        ),
        (
            PLUGIN,
            vec![("token_ref", "cred://hidden-ref-absent")],
            400,
            "auth.config.token_ref",
        ),
        // The plugin panics in `validate_config`.
        (
            PLUGIN,
            vec![("token_ref", "cred://hidden-ref-token"), ("panic", "1")],
            500,
            "",
        ),
    ] {
        let create = CreateUpstreamRequest::builder(fx.server(), HTTP_PROTOCOL_ID)
            .alias("external-refused")
            .auth(auth(plugin, &config))
            .build();
        let update = UpdateUpstreamRequest::builder(fx.server(), HTTP_PROTOCOL_ID)
            .alias(ALIAS)
            .auth(auth(plugin, &config))
            .build();
        let created = fx.h.facade().create_upstream(ctx.clone(), create).await;
        let updated = fx.h.facade().update_upstream(ctx.clone(), id, update).await;
        for err in [created.unwrap_err(), updated.unwrap_err()] {
            assert_eq!(err.status_code(), status, "{config:?}: {err:?}");
            let problem = problem(&err).to_string();
            assert!(problem.contains(field), "{config:?}: {problem}");
        }
    }
}

/// An upstream stored while the plugin was linked fails closed once it is
/// not.
#[test]
fn an_unregistered_plugin_does_not_resolve() {
    let mut registry = AuthPluginRegistry::with_builtins(
        Arc::new(CredStoreSpy::empty()),
        None,
        TokenCacheConfig::default(),
        Arc::new(SsrfGuard::disabled()),
    );
    let hub = Arc::new(ClientHub::new());
    registry.set_external(Arc::new(HubAuthPlugins::new(Arc::clone(&hub))));
    assert!(registry.resolve(PLUGIN).is_err());

    // Looked up per use: a gear that initializes after OAGW is found.
    let plugin: Arc<dyn AuthPlugin> = Scripted::authenticating(Step::Token);
    hub.register_scoped(ClientScope::gts_id(PLUGIN), plugin);
    assert!(registry.resolve(PLUGIN).is_ok());
}

/// The kinds of a failed read a plugin can tell apart.
#[tokio::test]
async fn a_plugin_sees_why_a_read_failed() {
    use oagw_sdk::plugin::CredentialReader;
    let store = CredStoreSpy::empty();
    let ctx = SecurityContext::builder()
        .subject_tenant_id(Uuid::new_v4())
        .subject_id(Uuid::new_v4())
        .build()
        .unwrap();
    for (key, value, expected) in [
        (OTHER_KEY, Some("cred://a"), CredentialErrorKind::Undeclared),
        (TOKEN_KEY, None, CredentialErrorKind::NotConfigured),
        (TOKEN_KEY, Some("plain"), CredentialErrorKind::NotAccessible),
        (
            TOKEN_KEY,
            Some("cred://a"),
            CredentialErrorKind::NotAccessible,
        ),
    ] {
        let config = value
            .map(|v| (key.key().to_owned(), v.to_owned()))
            .into_iter()
            .collect();
        let secrets = super::DeclaredSecrets {
            credstore: &store,
            keys: &[TOKEN_KEY],
            config: &config,
            security_context: &ctx,
        };
        assert_eq!(secrets.read(key).await.unwrap_err().kind(), expected);
    }
}

/// Sets no header and makes `change` to the query.
struct Query(QueryChange);

#[async_trait]
impl AuthPlugin for Query {
    fn credential_keys(&self) -> &'static [CredentialKey] {
        &[]
    }

    async fn authenticate(&self, _: &mut AuthContext<'_>) -> Result<(), PluginError> {
        Ok(())
    }

    fn signs(&self) -> bool {
        true
    }

    async fn sign(&self, _: &SigningContext<'_>) -> Result<SigningOutput, PluginError> {
        Ok(SigningOutput::default().with_query(self.0.clone()))
    }
}

/// `QueryChange` reaches the wire the same way as a built-in signer's.
#[tokio::test]
async fn a_signer_may_replace_the_query() {
    let fx = Fx::new(Arc::new(Query(QueryChange::Replace("sig=1".into())))).await;
    assert_eq!(fx.get().await.unwrap(), StatusCode::OK);
    let recorded = fx.guard.recorded_requests().await;
    assert!(recorded[0].uri.ends_with("?sig=1"), "{}", recorded[0].uri);
}

/// A query change that adds nothing is no credential.
#[tokio::test]
async fn a_signer_that_adds_nothing_stops_the_request() {
    for change in [
        QueryChange::Keep,
        QueryChange::Remove,
        QueryChange::Replace(String::new()),
    ] {
        let fx = Fx::new(Arc::new(Query(change))).await;
        let err = fx.get().await.unwrap_err();
        assert_eq!(outcome(&err), (401, "AUTH_PLUGIN_INTERNAL".into()));
        assert!(fx.received().await.is_empty());
    }
}

/// `sign` may leave the credential `authenticate` set, not blank it.
#[tokio::test]
async fn a_signer_may_keep_but_not_blank_an_earlier_credential() {
    let fx = Fx::new(Scripted::new(Step::Token, Some(Step::Nothing))).await;
    assert_eq!(fx.get().await.unwrap(), StatusCode::OK);
    assert_eq!(fx.received().await, [["Bearer s3cr3t-token"]]);

    let blank = Step::Header("Authorization", "", false);
    let fx = Fx::new(Scripted::new(Step::Token, Some(blank))).await;
    let err = fx.get().await.unwrap_err();
    assert_eq!(outcome(&err), (401, "AUTH_PLUGIN_INTERNAL".into()));
    assert!(fx.received().await.is_empty());
}

/// A plugin that panics when asked what it needs is reported as failed, not
/// as missing.
#[tokio::test]
async fn a_plugin_that_panics_before_the_request_stops_it() {
    struct Broken;
    #[async_trait]
    impl AuthPlugin for Broken {
        fn credential_keys(&self) -> &'static [CredentialKey] {
            &[]
        }
        async fn authenticate(&self, ctx: &mut AuthContext<'_>) -> Result<(), PluginError> {
            ctx.set_header("authorization", "Bearer x");
            Ok(())
        }
        fn signs(&self) -> bool {
            panic!("plugin bug")
        }
    }
    let fx = Fx::new(Arc::new(Broken)).await;
    let err = fx.get().await.unwrap_err();
    assert_eq!(outcome(&err), (401, "AUTH_PLUGIN_INTERNAL".into()));
    assert!(fx.received().await.is_empty());
}
