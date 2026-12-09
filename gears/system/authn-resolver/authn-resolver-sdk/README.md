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
  `Rejection` / `RejectionReason`, `CachePolicy`, `WireSecurityContext`, `WireSecret`, `ScopeSet`.
- **`AuthNResolverBearerAuthenticator`** / `publish_bearer_authenticator` — the tenant-plane
  `BearerAuthenticator` over `AuthNResolverApi`.
- **`ServiceCredentials`** / `ClientCredentialsConfig` — a gear's own client credentials bound to
  the resolver.
- **`testing::MockAuthNResolver`** (feature `test-util`) — a scriptable fake of both contracts.
- **`AuthNResolverPluginSpecV1`** — the GTS schema plugins register their instances under.

Both contracts are platform-plane: the first argument is a plane marker, not the caller's
identity. Callers without one pass `PlatformSecurityContext::outbound_marker()`.

## Getting the client

```rust
use authn_resolver_sdk::AuthNResolverApi;

let authn = hub.get::<dyn AuthNResolverApi>()?;
```

Take it where it is used (lazily, after proxy wiring) unless the gear must refuse to start
without it.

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

`security_context(..)` refuses a success with a nil subject or tenant (`Internal`).

### `fresh`

`AuthenticationRequest::new(token).with_fresh(true)` re-runs the validation, bypassing result
reuse in the SDK and the plugin — for checks that must not use a reused result, such as step-up.
It is not an online revocation check: a plugin that validates JWTs locally still accepts a token
until its `exp`. Caching changes how long a *result* is reused; revocation depends on the
token's own lifetime and the IdP.

## Exchanging client credentials

`exchange_client_credentials` issues a token at the IdP, so it is never retried automatically.
Rejected credentials are `Ok(ClientCredentialsOutcome::Rejected)` (`InvalidClient`,
`InvalidScope`, `UnauthorizedClient`); a plugin that does not support the exchange answers
`Unimplemented`. A success is `Issued(ClientCredentialsResult)`; its context comes from
`result.security_context()?`, whose bearer is the issued `access_token` — a plugin may issue none
(static without a configured token), so check the bearer before sending it downstream.

- `.with_fresh(true)` bypasses result reuse: the OIDC plugin makes an issuance attempt, which
  concurrent callers may share and which may return the same token bytes; the static plugin
  returns its configured token. It does not promise a different token.
- `.after_rejection(token)` asks for a replacement of a token a downstream service refused
  (compare-and-refresh): a different live token if one is held, otherwise an issuance. It applies
  whether or not `fresh` is set.

A gear acting as itself uses `ServiceCredentials` and asks for a context every time it needs one,
never keeping the token or the context:

```rust
use authn_resolver_sdk::{ClientCredentialsConfig, ServiceCredentials};

// `config` is a `ClientCredentialsConfig` section (`client_id`, `client_secret`, optional
// `scopes`; both values support `${VAR}`), validated at init.
let credentials = ServiceCredentials::new(hub.get::<dyn AuthNResolverApi>()?, &config)?;
let deadline = tokio::time::Instant::now() + CALL_BUDGET; // the operation's original deadline
let ctx = credentials.security_context().await?;
let response = tokio::time::timeout_at(deadline, call_downstream(&ctx)).await??;
// Replay only when the downstream refused *this hop's bearer* before executing anything.
if response.rejected_this_bearer_before_execution() {
    // At most one replay, inside the same deadline. `StillRejected` means the resolver
    // returned the same token or none: do not replay, fail the call.
    let replacement = tokio::time::timeout_at(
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
    return Ok(tokio::time::timeout_at(deadline, call_downstream(&replacement)).await??);
}
Ok(response)
```

The SDK never replays a call itself, and `refreshed_security_context` checks only that the
bearer differs; the caller owns the identity check, the deadline and the single replay.

## Bearer adapter

The resolver publishes a `DynBearerAuthenticator` over `AuthNResolverApi`
(`publish_bearer_authenticator`) for the transports' tenant-plane middleware. Mapping:
`Rejected` → `InvalidToken`; `ServiceUnavailable` / `DeadlineExceeded` → `Unavailable`; any other
error → `Other` with fixed text.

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
assert!(mock.exchange_calls()[0].rejected_access_token.is_none());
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
`CachePolicy::MaxAge`) and caches expensive operations itself — for example, issued S2S tokens.
Its errors are normalised by the resolver: only `InvalidArgument`, `Unimplemented`,
`ServiceUnavailable` and `Internal` pass (with a neutral message), a `DeadlineExceeded` becomes
`ServiceUnavailable`, and anything else `Internal`.

## License

Apache-2.0
