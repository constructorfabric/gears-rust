//! Auth plugins supplied by other gears (ADR-0024).
//!
//! A gear in the gateway's process implements [`AuthPlugin`], publishes an
//! instance of [`AuthPluginV1`] and, in `init`, binds the implementation to
//! it with `toolkit::plugins::bind_plugin_instances::<AuthPluginV1, _>`. An
//! upstream then names that instance id in `auth.type`.
//!
//! The gateway treats the plugin as code it does not control:
//!
//! - the plugin gets a secret only through [`AuthContext::credential`] or
//!   [`SigningContext::credential`], for a key it declared in
//!   [`AuthPlugin::credential_keys`], read as the calling tenant;
//! - an error, a panic or a timeout fails the request, and nothing is sent;
//! - it cannot set a header the gateway owns (`Host`, `X-OAGW-*`,
//!   forwarding, hop-by-hop);
//! - ids under `cf.core.oagw.` belong to the gateway and never resolve to
//!   another gear's plugin.
//!
//! Error details are `&'static str`: the gateway logs them, and a fixed text
//! cannot quote a secret or a token.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use gts::GtsInstanceId;
use toolkit_gts::local::gts_type_schema;
use uuid::Uuid;
use zeroize::Zeroizing;

/// `gts.cf.core.oagw.auth_plugin.v1~`: auth plugin category. The gateway
/// publishes the schema; a plugin gear publishes an instance of it.
#[gts_type_schema(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.oagw.auth_plugin.v1~"),
    description = "Auth plugin category",
    properties = "id",
    base = true
)]
#[schemars(extend("additionalProperties" = true))]
pub struct AuthPluginV1 {
    /// The instance identifier (base-type contract).
    pub id: GtsInstanceId,
}

// ---------------------------------------------------------------------------
// Config keys
// ---------------------------------------------------------------------------

/// The path of `auth.config` in an upstream, before the key.
const CONFIG_PREFIX: &str = "auth.config.";

/// Whether `field` is `auth.config.<key>` with a non-empty key.
const fn is_config_field(field: &str) -> bool {
    let (field, prefix) = (field.as_bytes(), CONFIG_PREFIX.as_bytes());
    if field.len() <= prefix.len() {
        return false;
    }
    let mut i = 0;
    while i < prefix.len() {
        if field[i] != prefix[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// An `auth.config` key that holds a credential store reference
/// (`cred://...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialKey {
    field: &'static str,
}

impl CredentialKey {
    /// The key whose full field path is `field`, for example
    /// `auth.config.username_ref`.
    ///
    /// # Panics
    ///
    /// When `field` is not `auth.config.<key>`: at compile time in a
    /// `const`, which is where keys belong.
    #[must_use]
    pub const fn new(field: &'static str) -> Self {
        assert!(
            is_config_field(field),
            "a credential key is `auth.config.<key>`"
        );
        Self { field }
    }

    /// The full field path, as violations name it.
    #[must_use]
    pub const fn field(self) -> &'static str {
        self.field
    }

    /// The key in `auth.config`.
    #[must_use]
    pub fn key(self) -> &'static str {
        self.field.strip_prefix(CONFIG_PREFIX).unwrap_or(self.field)
    }
}

/// Why a plugin refuses an `auth.config`. An upstream write returns it as a
/// 400 field violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {detail}")]
pub struct ConfigViolation {
    field: &'static str,
    detail: &'static str,
}

impl ConfigViolation {
    /// `field` (`auth.config.<key>`) is missing or unusable, as `detail`
    /// explains.
    #[must_use]
    pub const fn new(field: &'static str, detail: &'static str) -> Self {
        Self { field, detail }
    }

    /// The field at fault.
    #[must_use]
    pub const fn field(&self) -> &'static str {
        self.field
    }

    /// What is wrong with it.
    #[must_use]
    pub const fn detail(&self) -> &'static str {
        self.detail
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why the gateway did not hand out a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialErrorKind {
    /// The plugin did not declare the key.
    Undeclared,
    /// `auth.config` has no such key.
    NotConfigured,
    /// The secret does not exist, is not accessible to the calling tenant,
    /// or the reference is malformed.
    NotAccessible,
    /// The credential store failed.
    StoreUnavailable,
    /// Any other failure of the read.
    Internal,
}

/// A failed [`AuthContext::credential`]. Return it with `?`: the gateway
/// maps it as it does for its own plugins (401 for a missing secret, 503 for
/// an unavailable store).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}: {reason}", .key.field)]
pub struct CredentialError {
    key: CredentialKey,
    kind: CredentialErrorKind,
    reason: &'static str,
    retry_after: Option<Duration>,
}

impl CredentialError {
    /// Reading `key` failed. A [`CredentialReader`] builds it.
    #[must_use]
    pub const fn new(key: CredentialKey, kind: CredentialErrorKind, reason: &'static str) -> Self {
        Self {
            key,
            kind,
            reason,
            retry_after: None,
        }
    }

    /// Carry the store's own retry hint.
    #[must_use]
    pub const fn with_retry_after(mut self, retry_after: Option<Duration>) -> Self {
        self.retry_after = retry_after;
        self
    }

    /// The key that was read.
    #[must_use]
    pub const fn key(&self) -> CredentialKey {
        self.key
    }

    /// The kind of failure.
    #[must_use]
    pub const fn kind(&self) -> CredentialErrorKind {
        self.kind
    }

    /// The failure as fixed text; never the reference.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        self.reason
    }

    /// The store's own retry hint, when it gave one.
    #[must_use]
    pub const fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }
}

/// Why an auth plugin could not authenticate the request. Any of them stops
/// it before anything is sent upstream.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PluginError {
    /// A secret could not be read.
    #[error(transparent)]
    Credential(#[from] CredentialError),
    /// The token endpoint did not answer or answered with a temporary
    /// failure: 503 `IDENTITY_PROVIDER_UNAVAILABLE`.
    #[error("token endpoint unavailable: {0}")]
    TokenEndpointUnavailable(&'static str),
    /// The token endpoint sent a response the plugin cannot use: 502.
    #[error("invalid token endpoint response: {0}")]
    InvalidTokenResponse(&'static str),
    /// The credentials were rejected: 401 `AUTH_PLUGIN_FAILED`.
    #[error("credentials rejected: {0}")]
    Rejected(&'static str),
    /// `auth.config` or the plugin's own configuration is unusable: 500.
    #[error("invalid configuration: {0}")]
    InvalidConfig(&'static str),
    /// The plugin cannot handle this request as the caller sent it: 400
    /// with a violation of `field`.
    #[error("{field}: {detail}")]
    InvalidRequest {
        /// What the caller sent: `path`, `method`, `body` or a header name.
        field: &'static str,
        /// Why it cannot be handled, and the fix. The caller sees it.
        detail: &'static str,
    },
    /// Any other failure: 401 `AUTH_PLUGIN_INTERNAL`.
    #[error("internal error: {0}")]
    Internal(&'static str),
}

// ---------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------

/// A secret value. Erased from memory on drop; `Debug` hides it.
pub struct Credential(Zeroizing<Vec<u8>>);

impl Credential {
    /// Wrap the bytes of a secret.
    #[must_use]
    pub fn new(value: Zeroizing<Vec<u8>>) -> Self {
        Self(value)
    }

    /// The bytes as stored.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credential(..)")
    }
}

/// Where a context's secrets come from. The gateway implements it over the
/// credential store; a plugin's unit tests implement it over fixed values. A
/// plugin cannot reach the reader through its context.
#[async_trait]
pub trait CredentialReader: Send + Sync {
    /// The secret referenced by `auth.config.<key>`.
    async fn read(&self, key: CredentialKey) -> Result<Credential, CredentialError>;
}

// ---------------------------------------------------------------------------
// Contexts
// ---------------------------------------------------------------------------

/// What both phases know about the call: who calls, the upstream's
/// `auth.config`, and the secrets.
#[derive(Clone, Copy)]
pub struct PluginCall<'a> {
    tenant_id: Uuid,
    subject_id: Uuid,
    config: &'a HashMap<String, String>,
    credentials: &'a dyn CredentialReader,
}

impl<'a> PluginCall<'a> {
    /// A call by `subject_id` of `tenant_id`. The gateway builds it, and a
    /// plugin's unit tests.
    #[must_use]
    pub fn new(
        tenant_id: Uuid,
        subject_id: Uuid,
        config: &'a HashMap<String, String>,
        credentials: &'a dyn CredentialReader,
    ) -> Self {
        Self {
            tenant_id,
            subject_id,
            config,
            credentials,
        }
    }
}

macro_rules! call_accessors {
    () => {
        /// The calling tenant. Secrets are read as this tenant, so a value
        /// derived from one (a cached token) must be keyed by it.
        #[must_use]
        pub fn tenant_id(&self) -> Uuid {
            self.call.tenant_id
        }

        /// The calling subject.
        #[must_use]
        pub fn subject_id(&self) -> Uuid {
            self.call.subject_id
        }

        /// The upstream's `auth.config`.
        #[must_use]
        pub fn config(&self) -> &HashMap<String, String> {
            self.call.config
        }

        /// The secret referenced by `key`, read now, as the calling tenant.
        ///
        /// # Errors
        ///
        /// The key is not one of [`AuthPlugin::credential_keys`], is absent
        /// from `auth.config`, or its secret cannot be read.
        pub async fn credential(&self, key: CredentialKey) -> Result<Credential, CredentialError> {
            self.call.credentials.read(key).await
        }
    };
}

/// The context of [`AuthPlugin::authenticate`]. The plugin does not see the
/// outbound request; it names the headers to set.
pub struct AuthContext<'a> {
    call: PluginCall<'a>,
    set_headers: Vec<(String, String)>,
}

impl<'a> AuthContext<'a> {
    /// A context with no header set yet.
    #[must_use]
    pub fn new(call: PluginCall<'a>) -> Self {
        Self {
            call,
            set_headers: Vec::new(),
        }
    }

    call_accessors!();

    /// Set an outbound header, replacing any line of that name. The gateway
    /// marks it sensitive. A name or value that is not valid in a header, a
    /// name set twice or a header the gateway owns fails the request.
    pub fn set_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.set_headers.push((name.into(), value.into()));
    }

    /// The headers set, in order.
    #[must_use]
    pub fn into_set_headers(self) -> Vec<(String, String)> {
        self.set_headers
    }
}

/// The body of the outbound request as [`AuthPlugin::sign`] sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SigningBody {
    /// The whole body. Empty for a request without one and for a WebSocket
    /// handshake.
    Buffered(Bytes),
    /// The body is streamed to the upstream; its bytes are not known yet.
    Streamed,
}

/// The outbound request as it will be sent (ADR-0023). It carries the
/// client's headers and body, so it has no `Debug`.
#[non_exhaustive]
pub struct SigningRequest {
    /// HTTP method.
    pub method: String,
    /// URL scheme: `http`, `https` or `wss`.
    pub scheme: String,
    /// Endpoint host as in the URL: an IPv6 address keeps its brackets.
    pub host: String,
    /// Endpoint port, also when the URL leaves out the scheme's default.
    pub port: u16,
    /// Path as sent, percent-encoding included.
    pub path: String,
    /// The gateway changed the client's path: it removed an empty, `.` or
    /// `..` segment, or removed or added a trailing `/`.
    pub path_rewritten: bool,
    /// Query as sent, without the `?`; `None` when the URL has none.
    pub query: Option<String>,
    /// Headers as sent: lowercase names, every line of a repeated name in
    /// order.
    pub headers: Vec<(String, Vec<u8>)>,
    /// The request body.
    pub body: SigningBody,
}

impl SigningRequest {
    /// A request without a query, headers or a body. Set the other fields on
    /// the value.
    #[must_use]
    pub fn new(
        method: impl Into<String>,
        scheme: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        path: impl Into<String>,
    ) -> Self {
        Self {
            method: method.into(),
            scheme: scheme.into(),
            host: host.into(),
            port,
            path: path.into(),
            path_rewritten: false,
            query: None,
            headers: Vec::new(),
            body: SigningBody::Buffered(Bytes::new()),
        }
    }
}

/// The context of [`AuthPlugin::sign`].
pub struct SigningContext<'a> {
    call: PluginCall<'a>,
    request: SigningRequest,
}

impl<'a> SigningContext<'a> {
    /// The signing context of `request`.
    #[must_use]
    pub fn new(call: PluginCall<'a>, request: SigningRequest) -> Self {
        Self { call, request }
    }

    call_accessors!();

    /// The outbound request.
    #[must_use]
    pub fn request(&self) -> &SigningRequest {
        &self.request
    }
}

/// The signing phase's change to the query. `Debug` hides a replacement: it
/// may carry a signature.
#[derive(Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryChange {
    /// Send the query as it is.
    #[default]
    Keep,
    /// Send the URL without a query.
    Remove,
    /// Send this query, without the `?`, exactly as given.
    Replace(String),
}

impl fmt::Debug for QueryChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Keep => "Keep",
            Self::Remove => "Remove",
            Self::Replace(_) => "Replace(..)",
        })
    }
}

/// What [`AuthPlugin::sign`] changes on the outbound request. `Debug` prints
/// header names only.
#[derive(Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SigningOutput {
    /// Headers to set, under the rules of [`AuthContext::set_header`].
    pub set_headers: Vec<(String, Vec<u8>)>,
    /// What happens to the query.
    pub query: QueryChange,
}

impl SigningOutput {
    /// Set a header.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<Vec<u8>>) -> Self {
        self.set_headers.push((name.into(), value.into()));
        self
    }

    /// Change the query.
    #[must_use]
    pub fn with_query(mut self, query: QueryChange) -> Self {
        self.query = query;
        self
    }
}

impl fmt::Debug for SigningOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.set_headers.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("SigningOutput")
            .field("set_headers", &names)
            .field("query", &self.query)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// The plugin
// ---------------------------------------------------------------------------

/// An outbound authentication plugin supplied by a gear other than OAGW.
///
/// Both phases run under the request deadline. The gateway drops the future
/// when it passes, at any await, so an implementation must not leave shared
/// state (a cached token) half-updated across one, and must not spawn tasks
/// that outlive the call.
///
/// A plugin that sets nothing in either phase, or only blank headers, fails
/// the request: it would otherwise go out unauthenticated.
///
/// Never put a secret in a panic message. The gateway drops the message, but
/// the panic hook of the process runs first and logs it.
#[async_trait]
pub trait AuthPlugin: Send + Sync {
    /// The `auth.config` keys that hold credential references. A write
    /// checks each one present, and only these can be read.
    fn credential_keys(&self) -> &'static [CredentialKey];

    /// Check `auth.config` when an upstream is written. It gets no secrets
    /// and must not do I/O. A stored config is not checked again, so the
    /// request phases must handle an unusable one too.
    ///
    /// # Errors
    ///
    /// The first violation.
    fn validate_config(&self, _config: &HashMap<String, String>) -> Result<(), ConfigViolation> {
        Ok(())
    }

    /// Set the credential headers. Runs before guards, header rules and
    /// transforms, for every request.
    async fn authenticate(&self, ctx: &mut AuthContext<'_>) -> Result<(), PluginError>;

    /// Whether the plugin has a signing phase. [`Self::sign`] is not called
    /// otherwise.
    fn signs(&self) -> bool {
        false
    }

    /// Whether [`Self::sign`] needs the whole body, for a streamed body of
    /// `declared_len` bytes (`None`: no `Content-Length`). A streamed body
    /// is then read in full, within the body size limit.
    fn signs_body(&self, _config: &HashMap<String, String>, _declared_len: Option<u64>) -> bool {
        true
    }

    /// Authenticate the final outbound request, right before it is sent.
    async fn sign(&self, _ctx: &SigningContext<'_>) -> Result<SigningOutput, PluginError> {
        Ok(SigningOutput::default())
    }
}

#[cfg(test)]
#[path = "plugin_tests.rs"]
mod tests;
