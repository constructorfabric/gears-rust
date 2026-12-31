# AuthN Resolver SDK

The SDK of the AuthN Resolver gear: the contracts consumers and plugins use, their models, the
bearer adapter for the HTTP/gRPC transports, a helper for gears acting as themselves, and a mock
for consumer tests.

## Overview

- **`AuthNResolverApi`** — what consumers call: `authenticate` (validate a bearer token) and
  `exchange_client_credentials` (OAuth2 client credentials → access token and security context).
- **`AuthNResolverPluginBackend`** — what plugins implement; the resolver selects one per vendor
  and delegates to it.
- **Models** — `AuthenticationRequest`, `ClientCredentialsRequest`, the outcomes
  `AuthenticationOutcome` / `ClientCredentialsOutcome` (`Authenticated`/`Issued` or `Rejected`),
  `Rejection` / `RejectionReason`, `CachePolicy`, `WireSecurityContext`, `WireSecret`,
  `TokenSha256`, `ScopeSet`.
- **`AuthNResolverBearerAuthenticator`** / `publish_bearer_authenticator` — the tenant-plane
  `BearerAuthenticator` over `AuthNResolverApi`.
- **`ServiceCredentials`** / `ClientCredentialsConfig` — a gear's own client credentials bound to
  the resolver.
- **`testing::MockAuthNResolver`** (feature `test-util`) — a scriptable fake of both contracts.
- **`cache::CacheTime`** (feature `test-util`) — controlled time for a resolving client's cache
  (`AuthNResolverApiRestResolvingClient::with_options_and_time`): it stands still until a test
  advances it.
- **`AuthNResolverPluginSpecV1`** — the GTS schema plugins register their instances under.

## Choosing credentials for an outgoing call

| Who is making the call? | What to use |
|---|---|
| A gear acting as itself on tenant data | Bind [`ServiceCredentials`](#exchanging-client-credentials) once per service identity. Pass the resulting `SecurityContext` to the downstream gear. |
| A gear acting on behalf of the current user | Forward the user's `SecurityContext` to the downstream tenant contract. |
| A workload calling a platform contract such as AuthN or the directory | Pass `PlatformSecurityContext::outbound_marker()` when initiating the call. ToolKit handles workload authentication on remote calls. |
| An HTTP client obtaining OAuth2 tokens directly from an integration's IdP | Use [`toolkit_auth::TokenProvider`](../../../../libs/toolkit-auth/README.md#outbound-oauth2-quick-start) with `with_bearer_auth` for HTTP bearer injection. |

The [two-plane authentication ADR](../../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md)
describes which credential the transport sends for each contract.

## Getting the client

```rust
use authn_resolver_sdk::AuthNResolverApi;

let authn = hub.get::<dyn AuthNResolverApi>()?;
```

Take it where it is used (lazily, after proxy wiring) unless the gear must refuse to start
without it.

## Out of process: the REST transport and the SDK cache

A gear consumes the resolver with

```rust
#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
```

plus `consume(contract = "AuthNResolverApi", ...)` in its `gear.gdl`, and the `rest-client`
feature on this SDK. With a resolver in the same process, `ClientHub` serves it locally. Without
one, proxy wiring installs `AuthNResolverApiRestResolvingClient`, which resolves `authn-resolver`
in the directory on each call that reaches the network. `#[consumes]` also registers a readiness
dependency: a host without a local resolver is ready only once an `authn-resolver` endpoint
resolves.

Only a resolver with `rest.enabled: true` serves `/authn-resolver/v1` and advertises itself in the
directory. The operator can enable this role on Flight Control or a dedicated deployment.
Local callers keep using the in-process binding. The role is off by default.
In both modes the resolver selects a plugin on first use. A discoverable endpoint
can still return `ServiceUnavailable` if no plugin matches the configured vendor.

| Client | Endpoint | Cache |
|---|---|---|
| `AuthNResolverApiRestResolvingClient::new(resolver, from, tuning)` | directory | `CachedAuthNResolver`, default options |
| `AuthNResolverApiRestResolvingClient::with_options(.., &options)` | directory | the given `AuthNClientOptions` (validated) |
| `AuthNResolverApiRestClient::new(ClientConfig)` | fixed | none |

Both enforce the bearer rule before any request (the resolving client before its cache): a token
over 16 KiB (`MAX_PRESENTED_TOKEN_BYTES`) or with a C0 control byte (`0x00`-`0x1F`) is answered
`Rejected(Invalid)` without an RPC.

Both rebuild every call error with fixed text, keeping only its category and `retry_after`, so
nothing a peer wrote reaches the caller or its logs. A `200` success whose identity has a nil
subject or tenant is `Internal`.

The SDK classifies a local HTTP request timeout as `DeadlineExceeded`. A gateway response with
HTTP `502` or `504` and no recognised canonical Problem becomes `ServiceUnavailable`.
This mapping applies only to the AuthN REST clients.

With the `rest-server` feature, `MAX_AUTHENTICATION_REQUEST_BYTES` gives the largest
compact JSON body the SDK can send for a bearer that passes the size and character
checks. The resolver uses this value as the minimum body limit when REST is enabled.

### The SDK cache

`CachedAuthNResolver` (feature `rest-client`) sits in front of the remote client. The full rules
are in [DESIGN §4.1](../docs/DESIGN.md#41-sdk-cache-behaviour); in short:

- **`authenticate`** — keyed by SHA-256 of the token. The plugin grants reuse with `MaxAge`.
  The SDK caps it at `inbound.max_ttl` from RPC start and at credential expiry for a success.
  An inbound `Rejection` defaults to `NoStore`. With explicit `MaxAge` it goes into a separate
  LRU, also capped by `inbound.negative.max_ttl`. Hits report only the remaining time.
  Errors are never stored. Concurrent callers share one load. A `fresh` check invalidates
  either verdict and bypasses both stores.
- **`exchange_client_credentials`** — keyed by client id, an HMAC of the secret under a random
  per-cache key, and the scopes. A token is reused until the earliest of the plugin's `MaxAge`,
  `max_ttl` (both from the start of the call) and `expires_at − safety_margin`.
- **Background refresh by digest.** The first call past a jittered 70–80% point of the reuse
  lifetime starts a background call carrying the SHA-256 digest of the held token
  (`replace_if_token_sha256`): a caching plugin returns a different live token it holds, or issues one
  replacement shared by every consumer of that resolver replica. Callers keep the current token
  meanwhile.
- **Failures.** After an error or a rejection the key backs off (`min_backoff` doubling up to
  `max_backoff`; each window jittered over `[delay, 2 × delay]`, at the cap over
  `[max_backoff / 2, max_backoff]`, never below `min_backoff`; measured on the monotonic clock): inside the window the last `Rejected`, or `ServiceUnavailable` with
  `retry_after`, is answered without a call. A live token keeps serving ordinary callers after
  `ServiceUnavailable` / `DeadlineExceeded`, and after any error of a background refresh (one log
  event per failed refresh: category and whether the token was kept); a rejection retires it.
  `acquisition_timeout` bounds each issuance.
- **Short-lived tokens.** A token living not much longer than `safety_margin` (60s with the
  30s default) is a degraded mode: when its reuse comes out empty, every call reaches the
  resolver until the plugin replaces the token.

Keys and tokens never appear in `Debug` output or logs. A cancelled caller does not cancel a
shared call for the others.

### Options

> Gear configuration cannot set the cache options below yet: the resolving client does not
> implement `toolkit::discovery::ConsumedClient`, so `clients.consumes.authn-resolver.options` is
> not read and startup logs a warning.
> Generated clients use the defaults and adjust the inbound budget for long HTTP timeouts.
> Manual clients can set the exact budgets with `with_options`.

`AuthNClientOptions` (serde, durations in humantime, unknown fields refused):

| Field | Default | Bound |
|---|---|---|
| `cache.inbound.max_ttl` | `5m` (`0` disables the cache, including call sharing and `max_in_flight`) | ≤ 24h |
| `cache.inbound.acquisition_timeout` | `35s` for discovery and validation together, even with caching off | non-zero, ≤ 24h |
| `cache.inbound.max_entries` | `10000` stored authentications | 1–100 000 |
| `cache.inbound.negative.max_ttl` | `30s` (`0` disables rejection reuse only) | ≤ 24h |
| `cache.inbound.negative.max_entries` | `10000` stored rejections | 1–100 000 |
| `cache.inbound.max_in_flight` | `256` concurrent calls; beyond, `ServiceUnavailable` | 1–4096 |
| `cache.s2s.max_ttl` | `1h` (`0` disables the cache) | ≤ 24h |
| `cache.s2s.max_entries` | `1024` stored tokens; a new one evicts the least recently used | 1–100 000 |
| `cache.s2s.max_in_flight` | `256` exchanges not yet settled; beyond, `ServiceUnavailable` (a background refresh waits) | 1–4096 |
| `cache.s2s.max_backoffs` | `1024` active retry delays and reservations for possible failures | 1–100 000 |
| `cache.s2s.safety_margin` | `30s` | ≤ 24h |
| `cache.s2s.min_backoff` / `max_backoff` | `1s` / `60s` | min non-zero; min ≤ max ≤ 24h |
| `cache.s2s.acquisition_timeout` | `30s` | non-zero, ≤ 24h |

Both acquisition budgets cover directory discovery and the HTTP request together.
The directory lookup also has its own time limit equal to the HTTP timeout (30s by default).
If the lookup or the acquisition times out, the SDK returns `ServiceUnavailable`.
If the HTTP request itself times out first, the SDK returns `DeadlineExceeded`.
For a `ClientTuning.timeout` above 30s, `AuthNResolverApiRestResolvingClient::new` sets the
total inbound budget to the HTTP timeout plus a 5s margin, capped at 24h.
If discovery takes longer than 5s, the HTTP request has less than its full timeout remaining.
The S2S acquisition budget stays at 30s regardless of HTTP tuning.
Use `with_options` to change it.

`validate()` names the offending field. Each LRU evicts its own least recently used entry.
Rejected tokens cannot evict authenticated identities. S2S rejections only participate in backoff.

This `AuthNClientOptions` example uses the default rejection limits for `with_options`.

```yaml
cache:
  inbound:
    acquisition_timeout: 35s
    negative:
      max_ttl: 30s
      max_entries: 10000
```

A plugin can opt in with `Rejection::new(reason).with_cache(CachePolicy::MaxAge(age))`.
For example, the OIDC plugin permits reuse for expired JWTs and unsupported token formats.
A missing signing key can become available on the next check, so that rejection uses `NoStore`.
Reusing a refusal only saves calls for repeated presentations of the same bearer.

Each new S2S exchange reserves a place under `max_backoffs` so that a failure cannot displace
another key's active retry delay. If the token can expire, the reservation lasts until the last
waiter takes the result or cancels. Running exchanges and these pending deliveries together
cannot exceed `2 × max_in_flight`. When no place is available, a new exchange returns
`ServiceUnavailable` and a background refresh waits for a later hit. Eligible hits and callers
joining an existing exchange still proceed.

### Transport security

Both AuthN REST clients require HTTPS by default. Requests carry bearer tokens or client
credentials, including `client_secret`. An HTTP endpoint fails at client construction, before
any bytes are sent. For a directory client this happens when a call needs the endpoint.
Readiness checks only that the directory returns an endpoint, so it can still pass.
A static endpoint (`clients.consumes.<dep>.endpoint`) is known at start-up, so an HTTP one
without `require_tls: false` in the same entry stops the process when the consumer is wired.

The OoP resolver serves HTTP. Use a TLS terminator with server certificate verification
or a trusted mesh that authenticates both peers, encrypts traffic and blocks direct access
to the resolver. When the mesh exposes an `http://` endpoint to the client, or for local
loopback tests, explicitly allow HTTP on the consumer:

```yaml
gears:
  my-gear:
    clients:
      consumes:
        authn-resolver:
          require_tls: false
```

The key must be in this entry. `clients.defaults.require_tls: false` does not opt the AuthN clients out.

For manual clients, use `ClientTuning { require_tls: Some(false), ..Default::default() }`
for directory resolution or `ClientConfig::new(url).with_require_tls(false)` for a fixed endpoint.

## Authenticating a token

A "no" is an answer, not an error: a rejected token is `Ok(AuthenticationOutcome::Rejected)`.
A `CanonicalError` means only that the call failed (no plugin, plugin or IdP unavailable,
transport failure), and it never turns into a rejection or into anonymity.

Every path either yields a `SecurityContext` or ends the request: when all rejections mean
"unauthenticated" to the caller, `into_result()` turns `Rejected` into `Unauthenticated`
(reason kept, nothing else):

```rust
use authn_resolver_sdk::{AuthNResolverApi, AuthenticationRequest};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

async fn authenticate(
    authn: &dyn AuthNResolverApi,
    request: AuthenticationRequest,
) -> Result<SecurityContext, CanonicalError> {
    let presented = request.bearer_token.clone();
    let result = authn
        .authenticate(PlatformSecurityContext::outbound_marker(), request)
        .await? // the call failed: never a rejection, never anonymity
        .into_result()?; // Rejected(reason) -> Unauthenticated
    // The context's bearer is the effective one: the plugin's access token when it
    // returned one, otherwise the presented token.
    result.security_context(presented.as_secret())
}
```

A caller that answers differently per reason matches the outcome instead, and still refuses
every path that is not `Authenticated`:

```rust
use authn_resolver_sdk::{AuthenticationOutcome, RejectionReason};

let ctx = match outcome {
    AuthenticationOutcome::Authenticated(result) => result.security_context(presented.as_secret())?,
    AuthenticationOutcome::Rejected(rejection) if rejection.reason == RejectionReason::Expired => {
        return Err(token_expired());
    }
    AuthenticationOutcome::Rejected(_) => return Err(invalid_token()),
    _ => return Err(invalid_token()), // an outcome added later: fail closed
};
```

`security_context(..)` returns `Internal` for a nil subject, a nil tenant or an empty exchanged `access_token`.

### `fresh`

`AuthenticationRequest::new(token).with_fresh(true)` re-runs the validation, bypassing result
reuse in the SDK and the plugin. It does not prove a recent login or a stronger authentication
method: step-up belongs to the IdP and the application. Nor is it an online revocation check: a
plugin that validates JWTs locally still accepts a revoked token until its `exp`.

## Exchanging client credentials

### Calling another gear as a service

Use `ServiceCredentials` for tenant-scoped service calls. Bind it once per identity after the
resolver client is available. Request a context for each operation. The SDK and plugin manage
token reuse. For example, [Orders](../../../bss/orders/orders/src/infra/gate/authority.rs)
binds credentials per seller and checks the returned tenant and service subject type before
calling Pricing or Products. Orders binds the local client or the remote proxy in `post_init`.

The exchange and the downstream call use different credentials.

1. `ServiceCredentials::security_context()` calls `exchange_client_credentials` with
   `PlatformSecurityContext::outbound_marker()`. The marker selects the platform plane and
   carries no credentials. Never use it to authorize an in-process caller. For a remote
   exchange the REST client gets the workload token from `InternalTokenProvider` and sends it
   in `X-ToolKit-Internal-Token`. The resolver authenticates the workload on receipt.
2. The resolver exchanges the configured client ID, secret and optional scopes for the
   service identity. The helper builds a tenant `SecurityContext` from the issued result.
   Pass that context to the tenant contract. Its generated REST client sends the issued
   access token as `Authorization: Bearer`.

```rust,ignore
use authn_resolver_sdk::{AuthNResolverApi, ServiceCredentials};
use tokio::time::timeout_at;

// At startup, after expanding the ClientCredentialsConfig section.
// Omit scopes to request the provider's defaults.
let credentials = ServiceCredentials::new(hub.get::<dyn AuthNResolverApi>()?, &config)?;

// For each operation, include credential acquisition in the original deadline.
let deadline = tokio::time::Instant::now() + CALL_BUDGET;
let ctx = timeout_at(deadline, credentials.security_context()).await??;
let response = timeout_at(deadline, call_downstream(&ctx)).await??;
// Replay only when the downstream refused *this hop's bearer* before executing anything.
if response.rejected_this_bearer_before_execution() {
    // At most one replay, inside the same deadline. `StillRejected` means the resolver
    // returned the same token. Stop without replaying the call.
    let replacement = timeout_at(
        deadline,
        credentials.refreshed_security_context(&ctx),
    )
    .await??;
    // Credential rotation may change the principal: never replay as someone else.
    if replacement.subject_id() != ctx.subject_id()
        || replacement.subject_tenant_id() != ctx.subject_tenant_id()
    {
        return Err(principal_changed());
    }
    return Ok(timeout_at(deadline, call_downstream(&replacement)).await??);
}
Ok(response)
```

The SDK never replays a call itself, and `refreshed_security_context` checks only that the
bearer differs. The caller owns the identity check, the deadline and the single replay.

### How a remote resolver authenticates the calling workload

The outbound marker carries no token. For a remote call, ToolKit bootstrap creates the
process's `InternalTokenProvider` from `oop_http.internal_auth`. The runtime passes it to
the client through `ClientTuning` during `#[toolkit::consumes]` wiring. A manually constructed
REST client needs the provider in its own client configuration. Local calls use no HTTP header.

In Kubernetes, mount a projected ServiceAccount token in the **calling pod**. Set
`present.token_path` to that file. ToolKit reads it at startup and periodically reloads it
to follow rotation. The REST transport reads the current token on every network call.
The receiving host uses `verify.audiences` for Kubernetes TokenReview. The projected
token's audience must match. A process that both calls and serves platform APIs uses both blocks.

```yaml
oop_http:
  internal_auth:
    provider: kube
    present:
      token_path: /var/run/secrets/tokens/toolkit-internal/token
    verify:
      audiences: [toolkit-internal]
```

This example assumes a host built with `toolkit/k8s-auth` for inbound verification.
The dedicated [`authn-resolver-oop` binary](../authn-resolver/Cargo.toml) currently omits
that feature. See the [platform authentication ADR](../../../../docs/arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md)
for the deployment model.

### Direct exchange

Use `AuthNResolverApi::exchange_client_credentials` directly when you need the raw
`ClientCredentialsOutcome`, its cache policy or explicit control over issuance.

`exchange_client_credentials` issues a token at the IdP, so it is never retried automatically.
Rejected credentials are `Ok(ClientCredentialsOutcome::Rejected)` (`InvalidClient`,
`InvalidScope`, `UnauthorizedClient`); a plugin that does not support the exchange answers
`Unimplemented`. Every `Issued(ClientCredentialsResult)` must include a nonempty `access_token`.
`result.security_context()?` carries it as the service bearer. A missing or null field fails
decoding, and the resolver and SDK reject an empty token.

Plugin authors pass the bearer directly to `ClientCredentialsResult::new(identity, cache, token)`.
For the static development plugin, set `bearer_token` on each `s2s_credentials` entry.

- `.with_fresh(true)` bypasses result reuse. Use it after a change to the client's grants when
  even a different cached token may predate the change. The OIDC plugin makes an issuance attempt, which
  concurrent callers may share; the static plugin returns its configured token. It does not
  promise a different token.
- `.replacing(&token)` asks for a replacement of a token a downstream service refused
  (compare-and-refresh). Only the SHA-256 digest of the token travels
  (`replace_if_token_sha256`, 43 base64url characters): a different live token if one is held,
  otherwise an issuance. The caller never gets the old token back on an error. It takes
  precedence over `fresh`.

## Bearer adapter

`AuthNResolverBearerAuthenticator` is the `BearerAuthenticator` an `OoP` host's tenant-plane
middleware (`security_context_middleware`) calls, over any `AuthNResolverApi`. The adapter and
API Gateway use `bearer::authenticate_bearer` to validate a parsed bearer. The resulting context
carries the exchanged access token if present, otherwise the presented token.

On failure, `bearer::BearerFailure` retains safe diagnostic labels for the gateway. The adapter
maps a rejected user bearer to `InvalidToken`, unavailability or a deadline to `Unavailable`,
and any other failure (including a workload rejection) to `Other` with fixed text.

### Bootstrap: publishing the authenticator

`publish_bearer_authenticator(hub)` registers the adapter over the hub's `AuthNResolverApi` as
the hub's `DynBearerAuthenticator`, unless one is already registered: an explicitly injected
authenticator keeps precedence. It returns whether it registered one, and fails when the hub
has neither.

- **Host with the resolver gear.** The resolver publishes it during its own `init`.
- **Host without a local resolver.** A gear of the host consumes the contract and publishes
  the adapter over that client in `post_init`, after proxy wiring. The `OoP` runtime reads the
  hub's authenticator after the `start` phase and installs the tenant-plane middleware before
  it serves the routes:

  ```rust
  #[toolkit::gear(name = "authn-bridge")]
  #[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
  struct AuthnBridge;

  // in post_init:
  authn_resolver_sdk::publish_bearer_authenticator(&ctx.client_hub())?;
  ```

  The registration is visible to every view of the process hub. When the client lives in a
  view of its own (an owner-scoped proxy), `publish_bearer_authenticator_from(view, process_hub)`
  takes it from there. The worker variant of `cf-api-contracts-consumer`
  (feature `oop_remote_authn`) is a complete example.

Base ToolKit has no dependency on this SDK: the bridge is an ordinary gear of the host.

## Testing consumers

Enable `test-util` on the SDK as a dev-dependency only, and register the mock in `ClientHub`:

```toml
[dev-dependencies]
authn-resolver-sdk = { package = "cf-gears-authn-resolver-sdk", path = "<path>/authn-resolver-sdk", features = ["test-util"] }
```

```rust
use std::sync::Arc;
use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{AuthNResolverApi, RejectionReason, WireSecurityContext};

let mock = Arc::new(MockAuthNResolver::new());
mock.on_authenticate(move |request| {
    Ok(if request.bearer_token.expose_secret() == "good" {
        MockAuthNResolver::authenticated(WireSecurityContext::new(subject, tenant, vec![]))
    } else {
        MockAuthNResolver::rejected(RejectionReason::Invalid)
    })
});
mock.exchange_returns(Ok(MockAuthNResolver::issued(
    WireSecurityContext::new(service, tenant, vec![]),
    "service-token",
)));
hub.register::<dyn AuthNResolverApi>(mock.clone());

// … exercise the consumer …
assert_eq!(mock.authenticate_call_count(), 1);
assert!(mock.exchange_calls()[0].replace_if_token_sha256.is_none());
```

`authenticate_returns` / `exchange_returns` answer every call the same way; `on_authenticate` /
`on_exchange` decide per request; `credentials_rejected(reason)` builds a rejected exchange; the
recorded calls (`authenticate_calls`, `exchange_calls`) and `assert_*_not_called` check what the
consumer sent. The mock also implements `AuthNResolverPluginBackend`.

## Implementing a plugin

Implement `AuthNResolverPluginBackend` and bind it to the plugin's GTS instance in `init`:

```rust
use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
    ClientCredentialsOutcome, ClientCredentialsRequest,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

#[async_trait]
impl AuthNResolverPluginBackend for MyPlugin {
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        // Validate req.bearer_token; an invalid or expired token is Ok(Rejected).
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        // OAuth2 client_credentials; Unimplemented if unsupported.
    }
}
```

The plugin decides how long a result may be reused (`CachePolicy::NoStore` or
`CachePolicy::MaxAge`); the policy permits the SDK to reuse it, whether or not the plugin stores
it. A plugin need not cache, but one without a cache runs the operation on every call that
reaches it (in-process callers have no SDK cache). A plugin that caches returns the remaining
lifetime on a hit, bypasses its cache for `fresh`, and for `replace_if_token_sha256` returns a
live token whose digest differs or issues one replacement. Renewal ahead of expiry is the SDK's
job. The full rules are in [DESIGN §4.2](../docs/DESIGN.md#42-rules-for-plugins).

The resolver normalises plugin errors: only `InvalidArgument`, `Unimplemented`,
`ServiceUnavailable` and `Internal` pass (with a neutral message), `DeadlineExceeded` becomes
`ServiceUnavailable`, and anything else `Internal`.

## License

Apache-2.0
