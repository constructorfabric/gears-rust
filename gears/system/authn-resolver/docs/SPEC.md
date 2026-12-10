# Spec: AuthN Resolver — contracts, SDK cache, out-of-process — V1

Status: draft (tracked; changes go in their own docs commits).
Branch: `authn-resolver-contract-oop` (worktree `gears-rust-worktrees/authn-resolver-contract-oop`), based on
`constructorfabric/main` at `7ff69dfc4`. One PR, one breaking change to the SDK.

## Branch history and source material

This work replaces branch `issue-5566` / PR #5743 (`[WIP] feat(authn-resolver)!: add bounded inbound and S2S
authentication caches`, one commit `c62bc192f`, +10.4k/−0.5k lines in 87 files). That branch built opt-in cache
wrappers (`CachingAuthenticator`, `ClientCredentialsProvider`) with cache tags, request cache control and a cache
origin in the result; no gear used them. The design here differs (contracts, cache in the SDK remote client,
outcomes instead of errors, OoP), so most of that commit is not carried over.

Why a new branch: the repository merges PRs with merge commits, so building on `issue-5566` would put the abandoned
design and its revert into `main`'s history. The fork `aviator5/main` lags upstream; base on `constructorfabric/main`.

Rules for the old branch:
- `issue-5566` is read-only source material; do not delete it until the new PR is merged.
- Port **by file or hunk** (`git show c62bc192f:<path>`, `git checkout c62bc192f -- <path>` followed by edits),
  never by cherry-picking the whole commit. Every ported piece is adapted to this spec and lands with its tests.
- When the new PR opens, close #5743 with a comment linking the new PR and one sentence on the design change
  (only with the user's OK). Its 9 reviews and 5 comments were about the old design; re-check them for points that
  still apply before closing.
- The old worktree has an unrelated uncommitted change in `gears/bss/orders/orders/src/infra/gate/authority.rs`
  that predates this work; leave it alone unless the user decides otherwise.

**Port from `c62bc192f`** (paths under `gears/system/authn-resolver/` unless stated):

| Piece | Where in `c62bc192f` | Target here |
|---|---|---|
| `ScopeSet` + `ScopeSetError` and tests | `authn-resolver-sdk/src/scopes.rs`, `scopes_tests.rs` | same paths |
| `ScopeSet` validation in the orders config | `gears/bss/orders/orders/src/config.rs` (`scope_set()`) | same, adapted to the new request type |
| `SecurityContext.expires_at` with RFC 3339 JSON (`rfc3339_option`, range error) | `libs/toolkit-security/src/context.rs`, `authenticator.rs` | same; **not** the `bin_codec` v2 change (`bin_codec.rs`, `tests/bin_codec.rs`): codec stays v1 byte-for-byte (§2) |
| Deadline (monotonic + wall), single-flight via watch, `lock_or_terminate`, jittered exponential backoff | `authn-resolver-sdk/src/local_cache.rs`, `client_credentials/mod.rs`, `client_credentials/registry.rs` | `authn-resolver-sdk/src/cache/` inside `CachedAuthNResolver` |
| Cache behaviour tests worth keeping (refresh ahead of expiry with a caching plugin, single-flight, cancellation, tracing of background loads) | `client_credentials/mod_tests.rs` (incl. ~`:903`), `local_cache_tests.rs`, `tests/cache_integration.rs`, `tests/client_credentials_tracing.rs`, `tests/client_credentials_subscriber.rs` | rewritten against `CachedAuthNResolver` and the §4 transitions |
| OIDC `ExchangedToken` + `rebase` | `plugins/oidc-authn-plugin/src/domain/ports.rs:36` | same, with the "only validated tokens" change (§5) |
| OIDC `exchange_deadlines`, `authenticate_cache_control` (→ `MaxAge`) | `plugins/oidc-authn-plugin/src/domain/authenticate.rs:414`, `:445` | same, returning `CachePolicy` |
| OIDC `authenticate_result_cache_ttl` config (default becomes 30s) and docs | `plugins/oidc-authn-plugin/src/config.rs`, `docs/config-example.yaml`, `docs/DESIGN.md` | same |
| `SingleFlightLease` (RAII) and cancellation tests | `plugins/oidc-authn-plugin/src/infra/single_flight.rs:65`, `jwks.rs`, `token_client.rs` | same |
| Firebase `VerifiedIdentity` with expiry | `plugins/firebase-authn-plugin/src/firebase.rs:127` | same, mapped to `Rejected` / `NoStore` (§5) |
| Doc updates that still hold (per-hop validation, S2S caching) | `docs/arch/authorization/DESIGN.md`, `docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md`, `docs/arch/toolkit-oop/{DESIGN,PRD}.md` | rewritten for this design |

**Do not port:** `authn-resolver-sdk/src/authenticator/` (`CachingAuthenticator`, `tags_tests.rs`),
`client_credentials/` as a public provider and its `builder.rs`/`registry.rs` API, `examples/cached_client_credentials.rs`,
`tests/client_credentials_example.rs`, `CacheTag`, `RequestCacheControl`, `CacheOrigin`, cache-control pass-through in
`authn-resolver/src/domain/{local_client,service}.rs` and its tests, the old `api.rs`/`plugin_api.rs` trait changes
(replaced by `contract.rs`), `bin_codec` v2, `oidc-authn-plugin/tests/caching_authenticator_integration.rs`.
Consumer edits in that commit (api-gateway middleware, step-up, orders, mini-chat, github-mirror-cli) are redone
against the new contract rather than ported.

## Objective

AuthN Resolver is a full gear: it must work both in-process and out-of-process.
Every gear that accepts a request calls `authenticate()`; with a remote resolver that is a network hop,
so the SDK's remote client caches results. The reuse lifetime is the intersection of several limits:
the **plugin** decides how long a given result is safe to reuse (it knows the semantics of its check:
stateless JWT vs stateful lookup, tokens without an expiry), the **SDK** has its own settings (freshness ceiling,
limits, S2S tuning), and `expires_at` bounds everything. No layer can extend the lifetime.
S2S gears obtain tokens through `exchange_client_credentials()`, and the SDK caches that method too,
refreshing ahead of expiry; this works the same whether or not the plugin caches tokens.

Cache levels:

| Level | Remote consumer | In-process consumer |
|---|---|---|
| SDK (`CachedAuthNResolver`) | in `AuthNResolverApiRestResolvingClient`: authenticate + exchange | none until #6106: `provides` hands out `LocalClient`, as in `main` |
| Resolver | none | none |
| Plugin | optional caches of its own (OIDC: JWKS, keys, S2S token cache) + `CachePolicy` | same |

A plugin may cache expensive operations; such a cache lives in the resolver process and is shared by all gears and
remote processes of that resolver replica (with a remote resolver, the main production topology, it is the only level
shared across consumer pods). The SDK cache saves the network hop and renews S2S tokens ahead of expiry. A plugin
with no cache and no background work is valid: the SDK stays correct, only sharing across consumers is lost.

Issues closed:

| Issue | Scope |
|---|---|
| #5521 | Move the consumer and plugin interfaces to `#[toolkit::contract]`; migrate all implementations and consumers |
| #5566 | Token lifetime in the exchange result; cache in the SDK remote client with refresh ahead of expiry, jitter, single-flight; the OIDC S2S token cache stores only validated tokens and returns the remaining lifetime |
| #5764 | REST projection, internal routes with independent workload authentication, GDL `provide`, provides/consumes, remote client, remote bootstrap of the tenant authenticator |
| #6275 (authn part) | Public authn SDK types are extensible: `#[non_exhaustive]`/constructors, requests are structs, canonical errors |
| #5520 | Shared `MockAuthNResolver` in the SDK (`test-util`); migrate every consumer test double in the workspace |
| #6197 (partially) | The plugin trait is declared as a `Backend` contract; scoped `provides` stays in #6197 |

Users:
- **Consumer gears** (api-gateway, settings-service step-up, orders, mini-chat, github-mirror-cli,
  OoP bootstrap through the bearer adapter) get the client through ClientHub / `consumes` without knowing
  whether it is local or remote; the remote client caches results.
- **Plugin authors** (OIDC, Firebase, static, external) implement `AuthNResolverPluginBackend` and set the
  reuse policy for results.
- **Operators** configure TTLs in the plugin config, the resolver placement (in-process / out-of-process),
  and transport security of the remote hop.

## Tech Stack

Rust (workspace toolchain), Tokio, `toolkit` / `toolkit-contract` (`#[toolkit::contract]`, `#[toolkit::rest_contract]`,
`#[toolkit::provides]`, `#[toolkit::consumes]`, `DirectoryResolvingClient`), `toolkit-canonical-errors`
(`CanonicalError`, RFC 9457), `toolkit-security` (`SecurityContext`, `PlatformSecurityContext`,
`BearerAuthenticator`), `secrecy` 0.10, `time`, `serde`, `utoipa` (through toolkit OpenAPI). No new external
dependencies without agreement.

## Commands

```
Build SDK+gear:   make build GEAR=authn-resolver
Test SDK+gear:    make test GEAR=authn-resolver
Plugins:          cargo test -p cf-gears-oidc-authn-plugin -p cf-gears-static-authn-plugin -p cf-gears-firebase-authn-plugin
REST features:    cargo test -p cf-gears-authn-resolver-sdk --features rest-client,rest-server,test-util
Feature isolation: cargo check -p cf-gears-authn-resolver-sdk --no-default-features
                  cargo check -p cf-gears-authn-resolver-sdk --no-default-features --features rest-client
                  cargo check -p cf-gears-authn-resolver-sdk --no-default-features --features rest-server
Consumers:        cargo test -p cf-gears-api-gateway -p cf-gears-settings-service -p cf-gears-bss-orders -p cf-gears-mini-chat
Framework:        cargo test -p cf-gears-toolkit-security -p cf-gears-toolkit -p cf-gears-toolkit-contract
Lint:             make check GEAR=authn-resolver   (+ cargo clippy --workspace --all-targets)
Full gate:        make check && make test
Semver:           cargo semver-checks -p cf-gears-authn-resolver-sdk   # major expected; check for nothing unexpected
```

## Project Structure

The number of crates does not change.

```
gears/system/authn-resolver/
  authn-resolver-sdk/        cf-gears-authn-resolver-sdk
    src/contract.rs          AuthNResolverApi, AuthNResolverPluginBackend (#[toolkit::contract])
    src/models.rs            AuthenticationRequest, ClientCredentialsRequest, AuthenticationOutcome,
                             ClientCredentialsOutcome, AuthenticationResult, ClientCredentialsResult,
                             WireSecurityContext, CachePolicy, WireCachePolicy, WireSecret,
                             RequestApiDto/ResponseApiDto markers (rest-server)
    src/scopes.rs            ScopeSet (ported from `c62bc192f`)
    src/error.rs             Rejection/RejectionReason, into_result, mapping plugin errors to CanonicalError
    src/cache/               CachedAuthNResolver (inbound + S2S), deadline/single-flight/backoff,
                             AuthNClientOptions / CacheSettings (serde, defaults, validate)
    src/bearer.rs            AuthNResolverBearerAuthenticator over Arc<dyn AuthNResolverApi>;
                             bootstrap helper that publishes DynBearerAuthenticator (§6.2)
    src/service_credentials.rs  ClientCredentialsConfig + ServiceCredentials (S2S helper, §2)
    src/rest.rs              #[toolkit::rest_contract] projection (features rest-client / rest-server)
    src/rest_client.rs       AuthNResolverApiRestResolvingClient = CachedAuthNResolver(generated resolving
                             client), re-exported from the crate root with new(resolver, from, tuning)
    src/testing.rs           MockAuthNResolver (feature test-util)
    src/gts.rs               AuthNResolverPluginSpecV1 (unchanged in meaning)
  authn-resolver/            cf-gears-authn-resolver: provides (local factory → LocalClient without a cache),
                             REST routes served by a gear-owned LocalClient, plugin selection,
                             scoped lookup of the Backend contract
  authn-resolver/gear.gdl    provide(AuthNResolverApi, internal REST base path); extension point →
                             AuthNResolverPluginBackend
  plugins/{oidc,firebase,static}-authn-plugin/   AuthNResolverPluginBackend implementations
  docs/SPEC.md               this file (tracked); plan/todo live next to it, also tracked
libs/toolkit-security/       SecurityContext.expires_at (JSON), bin_codec stays at v1
libs/toolkit/src/api/rest/extract/error.rs     neutral JSON rejection text (no input echo)
libs/toolkit-contract/src/runtime/canonical.rs TransportError::Timeout → DeadlineExceeded
gear.gdl of consumer gears   consume(AuthNResolverApi, …) in sync with #[consumes]
docs/arch/authorization/DESIGN.md, docs/arch/toolkit-oop/ADR/0008-…  update the description (no new ADRs)
```

What is ported from `c62bc192f` and what is not: see "Branch history and source material" above.

## Design

### 1. Contracts

```rust
#[toolkit::contract(gear = "authn-resolver", version = "v1")]
pub trait AuthNResolverApi: Send + Sync {
    /// Validate a bearer token. Platform plane: `ctx` is a plane marker
    /// (`PlatformSecurityContext::outbound_marker()` for callers without one).
    /// A rejected token is `Ok(Rejected)`, not an error.
    #[idempotency(SafeRead)]
    async fn authenticate(&self, ctx: PlatformSecurityContext, req: AuthenticationRequest)
        -> Result<AuthenticationOutcome, CanonicalError>;

    /// Exchange OAuth2 client credentials. Issues a token at the IdP: not retried automatically.
    /// Rejected credentials are `Ok(Rejected)`, not an error.
    #[idempotency(NonIdempotentWrite)]
    async fn exchange_client_credentials(&self, ctx: PlatformSecurityContext, req: ClientCredentialsRequest)
        -> Result<ClientCredentialsOutcome, CanonicalError>;
}

#[toolkit::contract(gear = "authn-resolver", version = "v1")]
pub trait AuthNResolverPluginBackend: Send + Sync { /* the same two methods */ }
```

- **A "no" is a result, not an error.** A rejected token or rejected client credentials come back as
  `Ok(…::Rejected)`; `CanonicalError` means only that the call failed. OAuth 2.0 Token Introspection works
  the same way (RFC 7662: an invalid token → `200 {"active": false}`, `401` only for the caller), and so does
  authz-resolver (`decision: false` + `deny_reason`). One more reason: passed through `Problem`,
  `CanonicalError` loses its reason codes, and for some categories the category itself
  (`docs/arch/toolkit-contract-binding/DESIGN.md:160`).
- Names follow the contract naming convention (`…Api`, `…Backend`).
- The plugin registers its Backend in ClientHub under the instance's GTS scope (as today); the resolver looks it up
  with `try_get_scoped::<dyn AuthNResolverPluginBackend>`. Plugins always run in the resolver's process.
- **Adding methods later is a breaking change today.** `#[toolkit::contract]` parses a default body but emits only
  the signature (`libs/toolkit-contract-macros/src/codegen.rs:86`), so a new method (for example #5643 token
  exchange) would break existing plugin impls. Default-body support in the macro is a prerequisite of #5643
  (Deferred); this work does not promise it.

### 2. Models (all `#[non_exhaustive]`, with constructors; serde + OpenAPI schemas)

| Type | Fields | Notes |
|---|---|---|
| `AuthenticationRequest` | `bearer_token: WireSecret`, `fresh: bool` | `new(token)` → `fresh=false`; `.with_fresh(true)`; a missing JSON `fresh` field = `false` |
| `ClientCredentialsRequest` | `client_id`, `client_secret: WireSecret`, `scopes: Option<ScopeSet>`, `fresh: bool`, `replace_token_sha256: Option<TokenSha256>` | `None` scopes = IdP defaults; an empty array on the wire is an error (§6.1); `.replacing(&token)` sets `replace_token_sha256` to the digest of `token` (compare-and-refresh, §4): "issue a new token if this one is still current"; takes precedence over `fresh`; not part of the cache key |
| `TokenSha256` | `[u8; 32]` | SHA-256 over the exact bearer bytes (no `Bearer ` prefix, no trimming, no JWT re-encoding), full length, no HMAC, no truncation; wire: exactly 43 canonical unpadded base64url characters (the encoding of DPoP `ath`, RFC 9449 §4.2), decoded strictly (non-canonical trailing bits rejected; a malformed value → `422`, never echoed); redacted `Debug`; never logged (§3, Boundaries) |
| `AuthenticationOutcome` | `Authenticated(AuthenticationResult)` \| `Rejected(Rejection)` | wire: tag field `outcome` = `authenticated` / `rejected` (§6.1) |
| `ClientCredentialsOutcome` | `Issued(ClientCredentialsResult)` \| `Rejected(Rejection)` | wire: `outcome` = `issued` / `rejected` |
| `Rejection` | `reason: RejectionReason` | no diagnostic text |
| `RejectionReason` | authenticate: `Invalid`, `Expired`; exchange: `InvalidClient`, `InvalidScope`, `UnauthorizedClient` | `#[non_exhaustive]`, wire snake_case; an unknown value → `Unknown` (still a rejection) |
| `WireSecurityContext` | `subject_id`, `subject_type: Option`, `subject_tenant_id`, `token_scopes`, `expires_at: Option` | wire DTO (`ToSchema`) in place of `SecurityContext`, without the bearer; named after what it carries — `principal` stays reserved for ADR-0005 `VerifiedPrincipal`; `token_scopes` keeps `[]` = nothing granted and `["*"]` = unrestricted |
| `AuthenticationResult` | `security_context: WireSecurityContext`, `cache: CachePolicy`, `access_token: Option<WireSecret>` | the presented bearer is not sent back over the network; `access_token` is set when the plugin exchanged the presented credential (future API keys) and is what travels downstream; `security_context(presented)` puts `access_token` into `bearer_token` when present, otherwise the presented token. Every current plugin returns `None` |
| `ClientCredentialsResult` | `security_context: WireSecurityContext`, `cache: CachePolicy`, `access_token: Option<WireSecret>` | `security_context()` builds the context with `bearer_token = access_token`; static: `Some` when a bearer is configured, otherwise `None` |
| `CachePolicy` | `NoStore` \| `MaxAge(Duration)` | domain type; the value is the **remaining** lifetime at response time |
| `WireCachePolicy` | `{"mode": "no-store"}` \| `{"mode": "max-age", "max_age_ms": u64}` | wire form of `CachePolicy` (§6.1): milliseconds rounded down, saturating on overflow; an unknown `mode` → `no-store` |
| `WireSecret` | `SecretString` | serde through `expose_secret`, OpenAPI `string`, redacted `Debug` |
| `ScopeSet` | ported from `c62bc192f` | deserialized through `ScopeSet::new` (limits, canonicalization) |

Request types and both outcome types implement `RequestApiDto` / `ResponseApiDto` under `rest-server`, as
`authz-resolver-sdk/src/models.rs:276` does; `OperationBuilder` requires them.

`SecurityContext.expires_at: Option<UtcDateTime>` (toolkit-security): RFC 3339 UTC in JSON, `serde(default)`,
through one shared RFC 3339 adapter for `UtcDateTime` in toolkit-security used by both `SecurityContext` and
`WireSecurityContext`. The builder setter takes `UtcDateTime`; `build()` fails with a new variant when the year is
outside `0..=9999` (not representable in RFC 3339), so a context that builds always serializes.
`SecurityContextBuildError` becomes `#[non_exhaustive]`. A plugin maps an unrepresentable JWT `exp` by operation:
on `authenticate` → `Rejected(invalid)`; on exchange (the IdP accepted the credentials and returned an unusable
token) → `Internal`, not cached.

**Identity of a success.** A success (`Authenticated`, `Issued`) whose `subject_id` or `subject_tenant_id` is the
nil UUID is unusable (`SecurityContext::is_anonymous()` would treat it as anonymous): the resolver turns it into
`Internal` before returning, and the SDK conversion refuses it before caching.
`bin_codec` (`x-secctx-bin`) stays at version 1 byte-for-byte: it encodes a separate v1 DTO without `expires_at`.
Branch `issue-5566` moved to version 2 and serializes `SecurityContext` itself; that change is not ported.

Helpers: `outcome.into_result()` → `Result<…Result, CanonicalError>` (`Rejected` → `CanonicalError::unauthenticated()`)
for in-process consumers who prefer `?`. That `CanonicalError` never crosses the network.

S2S helper. A gear that acts as itself (e.g. a background job on behalf of a root tenant) calls
`exchange_client_credentials()` every time it needs a context and keeps neither the token nor the
`SecurityContext`: reuse is the job of the SDK cache (remote) and the plugin cache, if the plugin has one (in-process). To avoid each
gear re-implementing the config section and the call, the SDK provides:
- `ClientCredentialsConfig` — a config section: `client_id`, `client_secret` (`SecretString`, redacted in `Debug`),
  optional `scopes`; implements `ExpandVars` for both fields (`${VAR}` deployments), skips the secret on serialize;
  `validate()` rejects values blank after expansion and parses scopes through `ScopeSet`.
- `ServiceCredentials` — the config bound to `Arc<dyn AuthNResolverApi>`, built once where the gear acquires the
  AuthN client (lazily, after proxy wiring, for consumers that may run remote — §6.2);
  `async fn security_context(&self) -> Result<SecurityContext, ServiceCredentialsError>` builds the request, calls
  the exchange with `PlatformSecurityContext::outbound_marker()` and returns the context;
  `async fn refreshed_security_context(&self, rejected: &SecurityContext)` asks for a replacement of the rejected
  bearer (`.replacing(&rejected bearer)`): it requires a present rejected bearer (none → `NoRejectedBearer`, zero exchanges) and returns the
  context only if its bearer is present and differs from the rejected one; otherwise
  `ServiceCredentialsError::StillRejected`, so the caller does not replay. `ServiceCredentialsError`
  (`#[non_exhaustive]`) keeps `Rejected(Rejection)` — a configuration error here — apart from `Call(CanonicalError)`.
  No cache and no stored token of its own; the secret never reaches `Debug`, errors or logs.

**Downstream `401` with an S2S token.** The client cannot tell a transient cause (revoked token, rotated key) from
a permanent one (the service never accepts this token). Rule (SDK README, rustdoc of `exchange_client_credentials`):
retry **once**, only for a `401` attributable to the bearer sent on that hop (the callee's authentication rejected it,
i.e. before execution), only the failed call and within its original deadline, using
`refreshed_security_context(&rejected)`; then return the error — never loop. The SDK never replays a call itself.
A replacement with a different subject or tenant (credential rotation) must be checked by the caller before replay.
Issuance is bounded by compare-and-refresh (§4, §5), not by time: per resolver replica (with a caching plugin) and per
SDK cache, at most one issuance per replaced token while a distinct successful replacement remains current and
reusable. Another replica, a plugin without a cache, eviction, restart or an ambiguous IdP response can add more;
there is no fleet-wide bound (an issuance rate limit is Deferred). No production call site adopts the retry in this
change: mini-chat's OAGW facade gives no reliable signal that its bearer was rejected, so it keeps today's deferred
handling; orders does not adopt it either.

Extensibility for deferred work: `client_address` (#6006), `principal: Option<VerifiedPrincipal>` (ADR-0005, not implemented yet) are added as new optional
fields. Multi-plugin (#6005) keeps any "not applicable" signal inside the resolver until it decides the final
outcome; a new wire `outcome` variant needs a rollout order where clients learn it before any server sends it.
An `outcome` variant unknown to the client is an `Internal` error, never a success.

### 3. Errors

Rejections are `Rejected` (§1, §2), not errors. `CanonicalError` remains only for failures; there are no
custom reason codes (they do not survive `Problem`, see §1). Classification is by category, never by `detail` text.

Server side (what the resolver answers):

| Situation | Canonical | HTTP |
|---|---|---|
| Malformed JSON | `InvalidArgument` | `400` |
| Wrong Content-Type | `InvalidArgument` | `415` |
| JSON of the wrong shape or type, `scopes: []` (rejected by `ScopeSet` during deserialization), a malformed `replace_token_sha256` | `InvalidArgument` | `422` |
| Empty `bearer_token` / `client_id` / `client_secret` (domain validation, same on local and REST paths) | `InvalidArgument` | `400` |
| Calling workload failed authentication (missing/invalid internal token, `MIXED_CREDENTIALS`) | from the middleware | `401` |
| Body above the limit | `InvalidArgument` | `413` |
| Plugin does not support the method (Firebase exchange) | `Unimplemented` | `501` |
| No plugin found; IdP/plugin unavailable, timeout inside the plugin, IdP `429`/`5xx` | `ServiceUnavailable` | `503` |
| Malformed or unusable IdP success response; internal error | `Internal` | `500` |

Client side (what the consumer sees), additionally:

| Situation | Canonical |
|---|---|
| Network failure, no endpoint, open circuit breaker | `ServiceUnavailable` (as today) |
| Transport deadline before the resolver answered | `DeadlineExceeded` — framework change: `TransportError::Timeout` maps to `DeadlineExceeded` instead of `Internal` (`libs/toolkit-contract/src/runtime/canonical.rs:60`), for all contracts |
| Success response that cannot be decoded, unknown `outcome` | `Internal` |

The plugin distinguishes "the IdP said no" (`Rejected`) from "the IdP did not answer or answered garbage" (an error).

**Normalisation at two boundaries.** The resolver `Service` normalises every backend error before logging or
returning it, for both bindings: the documented categories (`InvalidArgument`, `Unimplemented`,
`ServiceUnavailable`, `Internal`) pass with a neutral message and their retry hint; a backend `DeadlineExceeded`
becomes `ServiceUnavailable` (`503`; `504`/`DeadlineExceeded` is reserved for the consumer's own transport deadline);
any other category (notably `Unauthenticated`, which would break the `401` invariant) becomes `Internal`; only the category
is logged. The SDK additionally rebuilds every remote error from its category and retry hint, because a canonical
`401` and a plain-text intermediary `401` arrive as the same `CanonicalError` and either may carry peer-controlled
text.

Bearer adapter: `Rejected` → `AuthNError::InvalidToken`; `ServiceUnavailable` and `DeadlineExceeded` →
`AuthNError::Unavailable`; everything else (including `401` from the middleware and an unknown `outcome`) →
`AuthNError::Other` with a fixed text. A workload rejection never becomes "invalid user token". The S2S fallback
(§4) treats `ServiceUnavailable` and `DeadlineExceeded` alike.

**Secrets in diagnostics.** Secrets never appear in `detail`, Problem, Debug, spans, logs, or mock assertion
messages. Two known leaks are fixed in this work:
- ToolKit `Json<T>` copies `rejection.body_text()` into `field_violations[].description`
  (`libs/toolkit/src/api/rest/extract/error.rs:57`), which can echo input values. Framework change for all routes:
  every data error (wrong type, missing or unknown field, unknown variant — serde groups them, and the message is
  never inspected) is reported against `body` with one fixed description; syntax/EOF, content type and size stay
  distinct. Never a field path or the input (naming declared fields is a separate ToolKit improvement).
- OIDC `TokenResponse` and `CacheIdentity` print `access_token` and the secret fingerprint through derived `Debug`
  (`oidc-authn-plugin/src/infra/token_client.rs:49`, `:103`): redact both.

On the client side, a non-canonical response from an intermediary may carry a body excerpt in the transport error;
the SDK does not log or forward it.

### 4. SDK cache: `CachedAuthNResolver`

A decorator implementing `AuthNResolverApi` over `Arc<dyn AuthNResolverApi>`.

- **Where:** only in `AuthNResolverApiRestResolvingClient` = `CachedAuthNResolver` over the generated
  directory-resolving client; `consumes` registers it. Each `consumes` creates its own resolving client,
  so every gear in a remote process has its own cache instance.
- **Where not:**
  - in-process: `provides` publishes `LocalClient` without a cache (as in `main`); the plugin may cache expensive
    operations (§5). An SDK layer for local binding comes after the decision on
    [#6106 (comment)](https://github.com/constructorfabric/gears-rust/issues/6106#issuecomment-7510242332), see Deferred;
  - on the server: the REST routes are served by a gear-owned `LocalClient` (§6.2); there is no resolver-level cache.
- **Keys:** inbound — SHA-256(token) (high-entropy tokens); S2S — `(client_id, HMAC-SHA-256(cache key,
  client_secret), Option<ScopeSet>)` with a random key drawn when each cache is built, because a client secret may
  have low entropy.
  Keys and fingerprints are never logged or printed by `Debug`.
- **Reuse lifetime (intersection rule):** `min(remaining MaxAge from the plugin, expires_at, max_ttl from SDK settings)`,
  `MaxAge` and `max_ttl` counted from the start of the RPC. For S2S the margin applies to the expiry only:
  `min(RPC start + MaxAge, RPC start + max_ttl, expires_at − safety_margin)`; without a known `expires_at` that term
  is absent. `MaxAge` is the plugin's permission to reuse; the margin keeps a token from expiring in use.
  Time is stored as monotonic + wall clock. `NoStore`, or an unknown expiry without `MaxAge`, is not cached.
  A hit returns `CachePolicy::MaxAge(remaining)`; the client counts the remainder from the start of the RPC.
- **Delivery check:** a result past its `expires_at` at delivery is never handed out, whether it comes from the
  cache, from a shared load to waiters, or is `NoStore`. For S2S such a result counts as a failed load. A live result
  whose reuse budget is used up may still be delivered to the operation that loaded it.
- **Single-flight** per key; a cancelled caller does not cancel the shared load. Waiters that joined a load before
  its policy was known share its result even when it is `NoStore`; once the load completes, the next call goes to
  the plugin again.
- **Limits:**
  - inbound: `max_entries` bounds stored entries only; `max_in_flight` bounds concurrent loads separately. When the
    storage is full, a new key is still loaded (if a load slot is free) and its result delivered without storing it.
    A new key gets `ServiceUnavailable` without a load only when `max_in_flight` is exhausted. Inbound has no backoff
    records;
  - S2S: `max_entries` bounds stored entries, in-flight loads, backoff records and expiring deliveries still awaited
    together; when it is exhausted, a call that needs a new unit gets `ServiceUnavailable` without a load (a live
    stored entry is still served);
  - capacity is released when a load finishes or an entry expires; an S2S load whose issued result carries an
    expiry keeps its unit until the waiters that joined it have taken the result, so a delivery found expired can
    still record its backoff.
- **Three kinds of load:**

  | Kind | Trigger | Passed to the plugin | What callers get meanwhile |
  |---|---|---|---|
  | ordinary | miss | `fresh=false` | wait for the load |
  | background (S2S only) | the first call inside the 70–80% window of the lifetime (jittered); no timers | `fresh=false` + `replace_token_sha256` = digest of the current entry's token: a distinct live token the plugin already holds (another consumer's replacement) comes back, otherwise the plugin issues | the current entry, while it is within every reuse bound |
  | forced | `fresh: true` from the caller | `fresh=true` | the current entry is closed for serving immediately; the call waits for the load |

  **Background refresh asks to replace the token it holds.** It sends the digest of the current token, so the answer
  does not depend on the plugin's timing: a plugin cache that already holds a newer token returns it, one that still
  holds the same token issues one replacement shared by concurrent requests for that digest, and a plugin without a
  cache issues. With a remote resolver (the main production topology) N consumer processes of one resolver replica
  thus cause about one issuance per key and refresh cycle, not N; a plain call would keep returning the old token, and
  `fresh=true` would make every consumer issue its own. The window is computed from the reuse lifetime observed when
  the entry was stored (after a plugin hit the client does not know when the token was issued). Background and
  conditional (`401`) loads send the same predicate but stay distinct local kinds: during a background load callers
  keep getting the current entry; a conditional caller waits and checks the returned bearer.

  **No progress.** When a background load returns the same bearer, or a result with no later usable deadline, the
  result's policy is applied first (a `NoStore` or a shorter `MaxAge` retires or shortens the entry), then the next
  background attempt is set to the next window and not earlier than `min_backoff` from now. This is not failure
  backoff: ordinary, `fresh` and conditional calls are not suppressed.

  **Short-lived tokens** (a lifetime comparable to `safety_margin`, e.g. 60s with the 30s default) are a documented
  degraded mode: a pod whose reuse lifetime comes out empty stores nothing and makes one resolver call per S2S call
  until the plugin's entry is replaced. Not addressed in V1 (Deferred).

  A forced load does not join an ordinary or background load already in flight (either may be completed from the
  plugin cache); it coalesces only with another forced load.
  **Compare-and-refresh (S2S only).** A request with `replace_token_sha256` (after a downstream `401`, through
  `.replacing(&rejected)`): if a successful, currently stored entry within every SDK reuse bound (plugin `MaxAge`,
  `max_ttl`, safety margin, delivery check; `NoStore` never qualifies) holds a present token whose digest differs, it
  is returned without a load; otherwise the call is a conditional load sent with the same digest (`fresh` does not
  change it: the digest takes precedence). The SDK compares digests; it never keeps the rejected bearer. Joining is
  directional: a conditional caller may join an unconditional (plain `fresh`) load or a background load and then
  compare the returned bearer (on a match the caller starts its own conditional load); an unconditional caller never joins a conditional load, which the plugin may
  complete from its cache.
  Conditional callers coalesce only when their rejected tokens match; a caller with a different rejected token
  waits for the in-flight load and then rechecks against its own token (or joins a load known to issue).
  Backoff wins over both, as over `fresh`. A replacement equal to the rejected token does not count as a replacement
  (the next conditional caller may issue again); repeated unchanged-token issuance falls under the ordinary backoff
  only if the IdP errors. Plain `fresh` (explicit callers) keeps its meaning: always a new issuance.
  A late response from an older load does not resurrect the entry (internal generation). There is no public
  `invalidate`.
- **Failures and rejections (S2S):** rejections and errors are not cached as results. After an error or a rejection
  on a key, jittered exponential backoff applies until `retry_at`. Inside the window:
  - an ordinary or background call with a valid entry gets the entry (fallback only after `ServiceUnavailable` /
    `DeadlineExceeded`, and only while the entry is within every reuse bound); a conditional (`401`) caller never
    gets the old entry as a fallback; a `Rejected` on a background load retires the entry;
  - a call without a valid entry gets the last outcome without a new load: the same `Rejected`, or
    `ServiceUnavailable` with `retry_after`. Repeating a `Rejected` for the backoff window is the only negative
    caching, bounded by `max_backoff`;
  - backoff has priority over `fresh`: a forced call inside the window does not reach the IdP.

  A new secret is a new key, with no delay. Inbound (`authenticate`) has no backoff: a rejected token is simply
  not cached.
- **SDK settings:** public type `AuthNClientOptions { cache: CacheSettings }` — serde (humantime for durations),
  defaults, `validate()` with errors naming the field. After #6106 this is the schema of the
  `clients.consumes.authn-resolver.options` block.

  | Setting | Default | Meaning |
  |---|---|---|
  | `cache.inbound.max_ttl` | 300s | freshness ceiling for `authenticate`; `0` = do not cache |
  | `cache.inbound.max_entries` / `max_in_flight` | 10 000 / 256 | memory and protection against a validation stampede |
  | `cache.s2s.max_ttl` | 1h | ceiling for `exchange_client_credentials`; `0` = do not cache |
  | `cache.s2s.max_entries` | 1024 | entries + in-flight loads + backoff records |
  | `cache.s2s.safety_margin` | 30s | margin before `expires_at` (not subtracted from `MaxAge`) |
  | `cache.s2s.min_backoff` / `max_backoff` | 1s / 60s | behaviour on IdP errors and rejections |
  | `cache.s2s.acquisition_timeout` | 30s | timeout of a single load |

  The default `inbound.max_ttl` equals the plugin's ceiling and in practice does not limit anything: the plugin sets
  the default lifetime (OIDC 30s); the consumer can only shorten it.
- **Settings source:** until #6106 nothing can be configured through `consumes`: the generated code passes only
  `ClientTuning` to `RestResolvingClient::new`. So `new` takes the defaults;
  `with_options(AuthNClientOptions)` is for manual construction and tests. There is no key in the resolver config.
  Once #6106 adds `options` to the `consumes` wiring, the resolving client parses them into `AuthNClientOptions`
  (additive, the contract does not change). #6106 is not implemented in this work.

### 5. Plugin policy

The plugin controls caching only through the result's `CachePolicy`: `NoStore` or `MaxAge(remaining)`. This is
needed because only the plugin knows whether its check sees revocation (stateless JWT vs a DB/introspection lookup),
what lifetime a token without `exp` has, and it can decide per result. There are no tags, no push invalidation,
no caching of rejections beyond the S2S backoff window, and no keys that include request metadata (see Deferred).

**Plugins and caching (in DESIGN and in the `CachePolicy` docs).** A plugin may cache results and need not.
`CachePolicy` is the plugin's permission for the SDK to reuse a result, independent of whether the plugin stores it.
A plugin without a cache runs the operation on every call that reaches it: in-process consumers have no SDK cache
until #6106, so an expensive operation (introspection, token endpoint) then runs on every in-process call, while
remote consumers are bounded by their SDK cache. A plugin that caches returns the remaining lifetime on a hit,
bypasses its cache for `fresh`, and applies compare-and-refresh for `replace_token_sha256` (below). Renewal ahead of
expiry is the SDK's job; a plugin needs no background work.

**Caching window vs revocation window (in DESIGN, ADR-0008 and the `fresh` docs).** `MaxAge` bounds how long a
decision is reused; it does not make a plugin see revocation it cannot see. For a stateless JWT check, a token
revoked at the IdP keeps passing while its key and claims are unchanged, up to `exp`; key rotation is bounded by the
JWKS refresh policy plus the result-cache window below. `fresh=true` and a TTL of `0` re-run the check; they do not turn it into an online revocation
check. For a stateful lookup, the staleness bound is the source's freshness plus the remaining TTL. Step-up docs
state exactly this guarantee.
Signing-key removal is not visible immediately either: OIDC may validate from its bounded stale JWKS cache during
an IdP outage, and a result obtained just before that cutoff can then be reused. The extra window is documented per
operation: inbound — up to the result `MaxAge` (30s default, 300s maximum); S2S — up to the plugin token-cache TTL
and the SDK S2S ceiling, bounded by the token's expiry.

- **OIDC, inbound:** `MaxAge = min(authenticate_result_cache_ttl, exp − now)`, counted from the start of validation;
  `jwt.authenticate_result_cache_ttl` defaults to **30s**, maximum 300s, `0s` = `NoStore`. An invalid JWT →
  `Rejected(invalid | expired)`.
- **OIDC, S2S token cache.** The cache stays (config `s2s_oauth.token_cache` unchanged): it is the only S2S cache
  in-process and is shared by all remote consumers. Changes:
  - only a **validated** token is stored: after JWT validation and claim mapping, with the deadline at the earliest
    of `expires_in`, JWT `exp` and `token_cache.ttl` (`token_client.rs:223`, `authenticate.rs:332`);
  - `expires_at = min(JWT exp, OAuth expires_in)`; `MaxAge` = remaining of the stored deadline; a hit returns the
    remainder (`ExchangedToken::rebase`);
  - a plain call gets any live entry (no refresh point of its own: renewal ahead of expiry comes from the SDK);
  - `fresh` bypasses the read and always issues; concurrent forced issuances for a key share one POST and one outcome,
    including a failure;
  - with `replace_token_sha256` (it takes precedence over `fresh`), under the per-key lock and after lookup by the full
    credential key: a live entry whose token digest differs is returned (its own deadline and policy only — it cannot
    know a consumer's SDK limits); an equal digest or no live entry → issue, concurrent requests for the key sharing
    one POST and one outcome. The IdP may return identical bytes; the caller detects that;
  - a failed issuance never substitutes the old token: an error (the IdP did not answer or answered garbage) keeps
    the entry and is returned; a `Rejected` removes exactly the entry it would have replaced, never a newer one;
  - secret fingerprint: FNV-1a → SHA-256, never printed.
- **OIDC, token endpoint responses** (RFC 6749 §5.1–5.2):
  - the error body is parsed with a size bound; known pairs of status and `error` map to `Rejected`:
    `invalid_client` (`400`/`401`) → `InvalidClient`, `invalid_scope` (`400`) → `InvalidScope`,
    `unauthorized_client` (`400`) → `UnauthorizedClient`. `error_description` is never forwarded;
  - `invalid_request`, `unsupported_grant_type` and unknown errors → `Internal` (plugin request or configuration
    problem); `429`/`5xx` → `ServiceUnavailable`;
  - success: `access_token` must be non-empty and `token_type` must be `Bearer` (case-insensitive); otherwise the
    token is not forwarded and the result is `Internal`. The security context of the result comes from the existing
    S2S mapper (`s2s_oauth.claim_mapping`, `default_subject_type`) applied to the validated token, unchanged; the
    response `scope` does not override `token_scopes`. For first-party clients this is `["*"]` on both hops —
    narrowing first-party S2S tokens is not supported (documented; Deferred), and the plugin logs a secret-free
    warning when a first-party exchange requested explicit scopes;
  - client authentication stays `client_secret_post` (documented); `client_secret_basic` is Deferred;
  - retries on the plugin → IdP hop: only when the request was certainly not sent (connection refused before
    sending). No automatic retry after an ambiguous POST (timeout after sending, connection reset, `5xx`), so one
    load issues at most one token. `429`/`5xx` go to the SDK backoff instead.
- **Firebase:** `expires_at` from the verified `exp`, `NoStore`; a rejected ID token → `Rejected(invalid | expired)`;
  exchange is not supported → `Unimplemented`.
- **Static:** `NoStore`, `expires_at` unknown; an unknown token / wrong credentials → `Rejected`.

### 6. Out-of-process

Today the gear has neither REST nor gRPC (no `capabilities` declared). We add REST per ADR-0002
(`cpt-cf-adr-rest-first-oop`) following the authz-resolver pattern; the gear gets `capabilities = [rest]`.

#### 6.1 REST API

```rust
#[toolkit::rest_contract(base_path = "/authn-resolver/v1")]
pub trait AuthNResolverApiRest: AuthNResolverApi {
    /// `POST /authn-resolver/v1/authenticate`
    #[post("/authenticate")]
    async fn authenticate(&self, ctx: PlatformSecurityContext, req: AuthenticationRequest)
        -> Result<AuthenticationOutcome, CanonicalError>;

    /// `POST /authn-resolver/v1/exchange-client-credentials`
    #[post("/exchange-client-credentials")]
    async fn exchange_client_credentials(&self, ctx: PlatformSecurityContext, req: ClientCredentialsRequest)
        -> Result<ClientCredentialsOutcome, CanonicalError>;
}
```

Common to both routes:

| Aspect | Value |
|---|---|
| Base path | `/authn-resolver/v1`. No `/platform` segment: the gear has one contract, and it is a platform one (like authz) |
| Verb | `POST` for both. `authenticate` is `SafeRead`, but the token and the secret must not appear in the URL (logs, proxies), so they go only in the body |
| Path / query params | none |
| Visibility | internal: no `#[exposed]`. Served only when `rest.enabled: true` (default `false`): the instance that plays the remote AuthN role. When `false`, `register_rest` mounts nothing and `advertised_in_directory()` is `false`, so an embedded resolver (e.g. in flight-control or an OoP binary with `oop_module`) is neither reachable at its edge nor a directory candidate |
| Caller authentication | `X-ToolKit-Internal-Token` (generated client, `InternalTokenProvider`) → `internal_auth_middleware` → `PlatformSecurityContext`, policy `platform_authenticated`. No `Authorization` header: the token being checked is data, not the caller's identity; a request carrying both gets `401 MIXED_CREDENTIALS` |
| Transport security | the body carries bearer tokens, client secrets and issued access tokens. Deployment requirement: TLS with server certificate verification on the whole path, or an explicitly trusted mesh with mTLS / trusted TLS termination. Outside such a mesh, consumers set `require_tls: true` in `clients.consumes.authn-resolver`; the client then refuses a plaintext endpoint before sending the body. The platform default (`require_tls: false` outside FIPS, `runtime/config.rs:172`) is not changed |
| Content-Type | `application/json`; errors — `application/problem+json` (RFC 9457) |
| Success | `200` + JSON (the generator returns `200` for every method) |
| Body limit | `RestRouteOptions::body_limit("authenticate", …)` and `("exchange_client_credentials", …)`, config `gears.authn-resolver.config.rest.max_body_bytes`, default 64 KiB; above it — `413` |
| HTTP caching | `Cache-Control: no-store` on every response produced by the route handlers (`200` and handler Problems), via a layer on a sub-router in `register_rest` (the generator does not set response headers). A `401` from the outer auth middleware carries no credentials and is not covered |
| Retries | no `#[retryable]`: one SDK attempt per call. A single HTTP POST per call is guaranteed only where redirects are disabled: the OIDC token client disables them; the generated contract client follows same-origin redirects (ToolKit default, deliberately not changed here), and the resolver itself never answers `3xx` |
| OpenAPI | besides `.standard_errors()`, the routes document `501`, `503` explicitly (they are not added automatically) |

`POST /authn-resolver/v1/authenticate`

```json
// request
{ "bearer_token": "eyJhbGciOi...", "fresh": false }
```

| Field | Type | Required | Meaning |
|---|---|---|---|
| `bearer_token` | string | yes | token without the `Bearer ` prefix; empty → `400` |
| `fresh` | bool | no, `false` | re-run credential validation and bypass result reuse (SDK and plugin result caches); discovery and JWKS keep their own freshness policies |

```json
// 200 — token accepted
{
  "outcome": "authenticated",
  "security_context": {
    "subject_id": "0b6f…", "subject_type": "user", "subject_tenant_id": "7c1e…",
    "token_scopes": ["*"], "expires_at": "2026-12-08T10:15:00Z"
  },
  "cache": { "mode": "max-age", "max_age_ms": 30000 }
}

// 200 — accepted after an exchange by the plugin (e.g. a future API key): the access token to use downstream
{ "outcome": "authenticated", "security_context": { … }, "cache": { … }, "access_token": "eyJhbGciOi..." }

// 200 — token rejected
{ "outcome": "rejected", "reason": "expired" }
```

`reason` for `authenticate`: `invalid` (signature, issuer, audience, format, revoked) or `expired`.

`POST /authn-resolver/v1/exchange-client-credentials`

```json
// request
{ "client_id": "orders", "client_secret": "s3cr3t", "scopes": ["billing.read"], "fresh": false }
```

| Field | Type | Required | Meaning |
|---|---|---|---|
| `client_id` | string | yes | non-empty (`400`) |
| `client_secret` | string | yes | non-empty (`400`) |
| `scopes` | string[] | no | absent = IdP default scopes; `[]` → `422`; `ScopeSet` canonicalization and limits |
| `fresh` | bool | no, `false` | get a new token, bypassing caches (subject to S2S backoff, §4); when `replace_token_sha256` is present, compare-and-refresh applies regardless of `fresh` |
| `replace_token_sha256` | string | no | SHA-256 of the token to replace (§2 `TokenSha256`), 43 unpadded base64url characters: the resolver returns a different live token if it has one, otherwise issues (§4, §5); malformed → `422`; never logged or echoed |

This branch replaces `rejected_access_token` with `replace_token_sha256` before the contract ships, in one
coordinated change: request DTOs ignore unknown fields, so a peer of the other version would treat a conditional
request as an ordinary one. Mixed versions are not deployed.

```json
// 200 — token issued
{
  "outcome": "issued",
  "security_context": { "subject_id": "…", "subject_type": "service", "subject_tenant_id": "…",
                 "token_scopes": ["billing.read"], "expires_at": "2026-12-08T11:00:00Z" },
  "cache": { "mode": "max-age", "max_age_ms": 3540000 },
  "access_token": "eyJhbGciOi..."
}

// 200 — the IdP rejected the credentials
{ "outcome": "rejected", "reason": "invalid_client" }
```

`access_token` is absent when the plugin does not issue one (static without a configured bearer).
`reason` for exchange: `invalid_client` (wrong `client_id`/`client_secret`), `invalid_scope`, or
`unauthorized_client` (the client may not use this grant), as in the token endpoint response (RFC 6749 §5.2).
A plugin that does not support exchange (Firebase) answers with an `Unimplemented` error (`501`), not `Rejected`:
nobody checked the credentials; it is a configuration error.

Response types:
- **`security_context`** — a wire DTO in the SDK (`WireSecurityContext`, `ToSchema`): the `SecurityContext` fields
  without `bearer_token`. Not `principal`: ADR-0005 reserves that name for the future `VerifiedPrincipal`. `SecurityContext` in toolkit-security has no OpenAPI schema, and a separate DTO decouples
  the wire format from the internal type. The SDK builds a `SecurityContext` from it and inserts the bearer
  (`access_token` when present — for exchange always, for `authenticate` when the plugin exchanged the presented
  credential — otherwise the presented token). The presented bearer is never echoed back.
- **`access_token`** consequences: the api-gateway
  reverse proxy (`libs/toolkit-gateway/src/forward.rs`), on a successfully tenant-authenticated request, removes every incoming `Authorization` value and attaches exactly one
  effective bearer from the `SecurityContext` (sensitive header; fail closed if it cannot form a valid header);
  anonymous and `auth_disabled` traffic is forwarded as today (ToolKit change, decided). Step-up (settings-service) refuses an `Authenticated`
  result that carries `access_token`: it re-reads claims from the presented token, which an exchanged credential
  does not provide.
- **`access_token`** — optional on both results. Present in the response from day one so that clients understand
  it before any plugin issues one: a client that ignored it would forward the presented credential (e.g. a
  long-lived API key) downstream instead of the access token.
- **`cache`** — `WireCachePolicy`: `{"mode": "no-store"}` or `{"mode": "max-age", "max_age_ms": N}`,
  where `N` is the remaining lifetime at response time. The client treats an unknown `mode` as `no-store`.
- `expires_at` — RFC 3339 UTC `date-time`, optional (`null`/absent = expiry unknown).

Errors (Problem, status from `CanonicalError`) — only call failures, never a "no". The invariant: **`401` means
the calling workload failed authentication.** Full list in §3:

| Status | Canonical | When |
|---|---|---|
| `400` | `InvalidArgument` | malformed JSON; empty `bearer_token` / `client_id` / `client_secret` |
| `401` | from the middleware | the calling workload failed authentication (missing/invalid internal token, `MIXED_CREDENTIALS`) |
| `413` | `InvalidArgument` | body above the limit |
| `415` | `InvalidArgument` | wrong Content-Type |
| `422` | `InvalidArgument` | wrong JSON shape or types; `scopes: []` |
| `501` | `Unimplemented` | the plugin does not support the method (Firebase exchange) |
| `503` | `ServiceUnavailable` | no plugin found; IdP/plugin unavailable, timeout, IdP `429`/`5xx` |
| `500` | `Internal` | malformed or unusable IdP response on exchange; internal error (neutral detail) |

Parse-error Problems report `body` and the failure kind, never a path or the input (§3). A spike of invalid user tokens does
not look like an internal-token problem: it is `200 rejected`. The client's circuit breaker treats a Problem from
the resolver as an answer, not a failure (`runtime/breaker.rs`).

#### 6.2 Wiring

- **Remote role.** Only a resolver with `rest.enabled: true` serves and advertises the contract (§6.1); every
  embedded resolver keeps the default `false`, so directory discovery of `authn-resolver` can only find dedicated
  instances.
- **Hosting resolver.** `provides` registers the local factory product. `register_rest` serves the routes with a
  gear-owned `LocalClient`, not with whatever the Hub holds, so a provider wiring that selects REST for
  `AuthNResolverApi` cannot make the routes proxy to themselves. Such a provider wiring for the resolver's own
  contract is rejected at boot with the config path.
- **GDL.** `authn-resolver/gear.gdl`: `provide(AuthNResolverApi, …)` with the internal REST base path; the extension
  point names `AuthNResolverPluginBackend`. Consumer gears' `consume(...)` entries are kept in sync with their
  `#[consumes]`. GDL is validated with Gearbox (`gearbox validate --root .`), with no new diagnostics against the
  recorded baseline.
- **SDK export.** The crate root exports the decorated `AuthNResolverApiRestResolvingClient` with
  `new(resolver, from, tuning)`, the constructor `#[consumes]` calls by convention; the generated type of the same
  name stays in the `rest` module.
- Consumers declare `consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")`.
- **Initialization order (risk from #6106).** Remote proxies are wired after the whole group's `init`, so
  `ctx.client_hub().get::<dyn AuthNResolverApi>()` in `init` works only with a local provider, which
  `deps = [authn_resolver]` guarantees (it also force-links the resolver into the binary, and `consumes`
  then always resolves locally). Consumers obtain the client **lazily** (pattern: `OnceLock` in
  `settings-service/src/infra/step_up.rs`), not in `init`. `deps` of existing gears are left untouched
  (see Deferred).
- **Remote bootstrap of the tenant authenticator.** Today the runtime picks `DynBearerAuthenticator` from the
  process-wide Hub after `start` (`libs/toolkit/src/runtime/oop_serve.rs:1064`), and only the local resolver
  registers it in `init`. A `consumes` proxy lives in the owning gear's Hub view, which the process-wide lookup does
  not see. Owner of the bridge in a process without a local resolver: the **binary composition**. The SDK provides
  a helper that takes `AuthNResolverApi` from a given Hub view, wraps it in `AuthNResolverBearerAuthenticator` and
  publishes `DynBearerAuthenticator` into the process-wide Hub before the middleware is attached; the composition
  declares the `consumes` it uses. An explicitly configured authenticator keeps precedence. Base ToolKit gets no
  dependency on the AuthN SDK. The call runs in `post_init` of a small bridge gear that declares the
  `consumes` (the only hook after proxy wiring and before the middleware); no production binary adopts it in this work.

### 7. Consumer migration

api-gateway (default reuse), settings-service step-up (`.with_fresh(true)`), orders and mini-chat
(`exchange_client_credentials` through the contract; in-process, repeats are served by the OIDC token cache;
remote, also by the SDK cache), github-mirror-cli, the `examples/toolkit/api-contracts` gRPC example,
`AuthNResolverBearerAuthenticator`, comments in resource-group/account-management-sdk, OoP binaries that need the
remote bootstrap (§6.2).

Every consumer declares `#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi,
from = "authn-resolver")]` and obtains the client lazily on first use; places that take the client in `init` today
(api-gateway `gear.rs:1418`, orders) move to lazy acquisition if that does not break their startup behaviour;
otherwise they stay on `deps` with a note in the code.

### 8. Mock (#5520)

`authn_resolver_sdk::testing::MockAuthNResolver` (feature `test-util`): both methods, configured independently,
fixed or request-dependent responses, success / `Rejected` with any `reason` / every error category, per-method call
counters and call inspection, `assert_not_called`, isolated instances, concurrency-safe, explicit secret access and
redacted diagnostics; an unconfigured call is an explicit error.

Migration covers **every** consumer-side `AuthNResolverApi` test double and example in the workspace, found by an
inventory at the start of the work (known today: `MockAuthNResolverClient`/`RejectingAuthN` in api-gateway tests,
`FixedResolver`/`DownResolver` in step-up tests, `FakeResolver` in bearer.rs, orders doubles). Backend doubles
used for real plugin integration may stay. Consumers opt in through dev-dependencies only; the SDK builds without
`test-util`. The SDK README shows registering the mock in ClientHub as a trait object and configuring both
operations.

### 9. Related

`SingleFlightLease` (RAII, OIDC JWKS and token exchange) ported from `c62bc192f` is kept, with cancellation tests.

## Code Style

Follow `.cf-studio/config/rules/conventions.md`, `gear-patterns.md`, `api-contracts.md`, `security.md`.
References: `types-registry-sdk` (contract, cache decorator, resolving client, `testing_platform`),
`authz-resolver-sdk` (`rest.rs`, platform plane, DTO markers).

```rust
/// Request to validate a bearer token. `Debug` omits the token.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct AuthenticationRequest {
    /// The raw bearer token, without the `Bearer ` prefix.
    pub bearer_token: WireSecret,
    /// Re-run credential validation, bypassing result reuse in the SDK and the plugin.
    /// Discovery and JWKS keep their own freshness policies; this is not an online revocation check.
    #[serde(default)]
    pub fresh: bool,
}

impl AuthenticationRequest {
    /// Allow a result the plugin permitted to be reused.
    #[must_use]
    pub fn new(bearer_token: impl Into<SecretString>) -> Self {
        Self { bearer_token: WireSecret::from(bearer_token.into()), fresh: false }
    }

    /// Require a fresh validation (step-up, retry after a downstream rejection).
    #[must_use]
    pub fn with_fresh(mut self, fresh: bool) -> Self {
        self.fresh = fresh;
        self
    }
}

#[cfg(feature = "rest-server")]
impl toolkit::api::api_dto::RequestApiDto for AuthenticationRequest {}
```

Conventions: doc comments on public items; `#[must_use]` on builders; no `unwrap`/`expect` in production code;
tests in `*_tests.rs` via `#[path]`; secrets only in `SecretString`/`WireSecret`; no derived `Debug` on types that
hold secrets or fingerprints.

## Testing Strategy

- **Unit (SDK):**
  - models and serde against golden JSON: secrets, `fresh` default, `outcome`/`reason` tags, unknown `outcome` →
    error, unknown `mode` → no-store, `max_age_ms` rounding and overflow, `expires_at` optional `date-time`,
    `ScopeSet`; exported OpenAPI covers every `outcome` and `mode` branch, `WireSecret` as string, `fresh` default;
  - error mapping, including `DeadlineExceeded` → `Unavailable` in the bearer adapter;
  - cache on a paused clock: hit/miss, remaining TTL, `expires_at` bounds and the delivery check, `NoStore` with
    coalesced waiters, `Rejected` not cached, single-flight, caller cancellation, ordinary/background/forced
    transitions (a background load carries the digest of the current token; no progress — the same bearer, or no
    later deadline — applies the new policy first, incl. `MaxAge` → `NoStore`, and delays the next attempt to the
    next window and at least `min_backoff`, without suppressing other calls; a conditional caller that joined a
    background load and got its rejected token back starts its own conditional load; the old entry is served on a
    background error, never to a conditional caller; a `Rejected` on a background load retires the entry), `fresh` fencing and a late
    response, backoff (`Rejected` repeated, `ServiceUnavailable` with
    `retry_after`, priority over `fresh`), fallback only on `ServiceUnavailable`/`DeadlineExceeded`, refresh ahead
    of expiry, the shared `max_entries` bound with many keys, a clock jump, a short TTL, a slow RPC, a second secret
    with the same `client_id`; the S2S reuse lifetime `min(RPC start + MaxAge, RPC start + max_ttl, expires_at −
    safety_margin)` (60s token with the 30s margin warm and cold, 45s token, a slow RPC, unknown `expires_at`);
    `TokenSha256`: known-answer wire value, malformed and non-canonical encodings → `422`, absent from diagnostics.
- **Unit (plugins):** OIDC policy (30s default TTL, 0s, ceiling, exp); only validated tokens enter the token cache;
  JWT `exp` shorter than `expires_in`; an unusable token once, then a good one — the next exchange recovers without
  waiting for the old TTL; remainder on a token cache hit; `fresh` bypasses the read; a plain call gets any live
  entry; `replace_token_sha256`: an equal digest issues once for concurrent callers, a different digest gets the live
  entry, the digest wins over `fresh`; a failed issuance returns the error and keeps the entry (no substitution of the
  old token), a `Rejected` removes exactly that entry; a forced rejection followed by
  an ordinary exchange on the same key; error body parsing (`invalid_client` 400/401, `invalid_scope`,
  `unauthorized_client`, unknown error, oversized body); `token_type` check; granted `scope`; no retry after an
  ambiguous POST; SHA-256 fingerprint; redacted `Debug`; Firebase/static policies and rejections.
- **Integration (in-process):** resolver + plugin through ClientHub; `provides` hands out `LocalClient` without an
  SDK cache (a repeated `authenticate` reaches the plugin); gateway middleware; step-up passes `fresh` down to the
  plugin; orders/mini-chat exchange: the repeat is served by the OIDC token cache.
- **Integration (remote):** through stock `#[consumes]` wiring (no hand-built decorator), REST round-trip of both
  methods (`rest-client` + `rest-server`):
  - success, `200 rejected` for a bad token and for bad credentials, `401` only for a missing/invalid workload token
    and for `MIXED_CREDENTIALS`, unavailable resolver, a slow handler → `DeadlineExceeded` → `Unavailable` and the
    S2S fallback, bearer adapter mapping, `access_token` over REST;
  - call counts per hop consumer → resolver → plugin → **token endpoint**: two normal calls = one network call;
    `NoStore` every time; `fresh` reaches the plugin; N concurrent S2S calls = one issuance; background refresh
    issues a new token (token and deadline differ before and after); staggered SDK caches on one resolver with a
    held issuance (deterministic, not wall-clock polling): SDK → resolver calls and token-endpoint POSTs counted
    separately with exact expected values, an ordinary caller completes before the held POST is released, and the
    caches share one replacement per cycle; the same bearer on two resolver replicas, a different older bearer on
    replica B, a `401` after SDK eviction or `NoStore`, a definitive rejection during refresh; the SDK against a
    plugin without a cache returning `MaxAge` and `NoStore`;
  - HTTP surface on the final listener with middleware: `400`/`415`/`422`/`413` (body limit at exactly 64 KiB and
    one byte above, for both operations), `501`, `503`, `no-store` on handler responses; for every documented error,
    the HTTP status, the Problem and the OpenAPI entry are checked separately;
  - `require_tls: true` refuses a plaintext endpoint before the body is sent;
  - hosting resolver with a REST provider wiring for its own contract fails at boot;
  - the remote scenario runs on a consumer that does not have `authn_resolver` in `deps` (not on api-gateway).
- **Equivalence (local vs REST):** the same scenarios through both bindings compare subject UUID, optional
  `subject_type`, tenant UUID, exact granted scopes (`[]`, `["*"]`, a narrow grant), `expires_at` and the restored
  bearer; static with and without a configured bearer; the input bearer is not echoed by `authenticate`.
- **Remote role:** both an embedded resolver (`rest.enabled: false`) and a dedicated one booted against one
  directory — the directory lists exactly the dedicated endpoint under `authn-resolver`, then call counters show the
  consumer reaches only it.
- **Remote bootstrap:** a committed SDK test of the helper (register-if-absent, precedence, mapping), plus E2E in a new
  `authn_resolver` suite (types-registry style: scenario documents with IDs, scenario-bound tests): the resolver in
  its own OoP process (`rest.enabled: true`) and a worker without the resolver and plugins, resolved through the
  directory, without hand-placing the bridge in the Hub: tenant endpoint with a valid bearer, a rejected bearer, an unavailable resolver, and a
  workload rejection that must not become "invalid user token"; an explicit authenticator keeps precedence. The E2E
  covers valid, rejected and unavailable (stop/restart of the resolver process); workload rejection and precedence are
  covered by the Rust tests.
- **Wire compatibility:** `x-secctx-bin` v1 golden bytes taken from `main`, decoded and encoded byte-for-byte on
  both sides.
- **GDL:** `gearbox validate` of `authn-resolver/gear.gdl` and the consumer `consume` entries.
- **SDK settings:** `AuthNClientOptions` serde/defaults/validate (errors name the field); intersection rule
  (SDK `max_ttl` shortens the plugin's `MaxAge` but never extends it; `0` disables); resolving client: `new` —
  defaults, `with_options` — the given values.
- **Diagnostics:** a synthetic secret is searched in the **whole** Problem, `Debug`, spans, logs and mock assertion
  messages for: a wrong-typed field next to a secret, malformed JSON, a malformed IdP response, a non-canonical
  response from an intermediary.
- **Mock (#5520):** used from a separate consumer through a dev-dependency; the SDK builds without `test-util`.
- **Feature isolation:** client-only and server-only builds (see Commands), so Cargo feature unification does not
  hide a missing dependency.
- Coverage: the repository target of 80% lines for the affected crates.

## Boundaries

- **Always:** keep embedded mode working; secrets only in secret types; canonical errors on the wire;
  run the affected crates' tests before considering a step done; update DESIGN/README as you go.
- **Approved framework changes** (decided 2026-12-08): neutral JSON rejection text in ToolKit `Json<T>` for all
  routes; `TransportError::Timeout` → `DeadlineExceeded` in `toolkit-contract` for all contracts.
- **Ask first:** new external dependencies; any other change to framework crates (`toolkit-contract*`, `toolkit`)
  beyond what the projection needs; changes to the `x-secctx-bin` wire format; new ADRs; changes to public
  types outside authn (authz, tenant-resolver, RG); changing the platform `require_tls` default.
- **Never:** mix a SPEC.md/plan.md/todo.md change into a code commit (they go in their own docs commits); log or print tokens/secrets/their hashes or fingerprints; weaken or
  delete existing tests without a replacement; turn an authentication failure or rejection into success/anonymity;
  add crates.

## Success Criteria

1. `AuthNResolverApi` and `AuthNResolverPluginBackend` are `#[toolkit::contract]`; the old `AuthNResolverClient`
   and `AuthNResolverPluginClient` are removed; all implementations and consumers are migrated; the workspace builds,
   including client-only and server-only SDK builds.
2. `exchange_client_credentials` returns `expires_at` and `CachePolicy`; OIDC returns the issued `access_token`
   only after validating it (`token_type`, JWT, claims); `token_scopes` come from the validated token through the S2S mapper, so the next hop that authenticates the token sees the same scopes when the mappings agree.
3. Remote consumers get the SDK cache without code changes: a repeated `authenticate` of the same token within the
   policy does not reach the network once its result is stored (not when the storage was full); after a `NoStore` load completes, the next admitted call starts a new load (callers that joined
   it while in flight share its result); a `fresh` call always runs a forced validation at the plugin — concurrent
   `fresh` calls may share one — except inside the S2S backoff window or when capacity refuses the key before loading;
   an exchange carrying `replace_token_sha256` follows compare-and-refresh instead (a distinct live token is returned
   without issuance, §4). In-process, `provides` hands out `LocalClient` without an SDK cache (behaviour as in `main`);
   REST routes are served by a gear-owned `LocalClient` without a server-side cache.
4. S2S in the SDK cache: background refresh carries the digest of the current token and replaces it ahead of expiry
   (counted at the token endpoint; token and deadline change across a cycle); SDK caches served by one resolver
   replica share the plugin's replacement, about one issuance per key and cycle rather than one per cache (per
   replica; no fleet-wide bound); without a plugin cache the SDK stays correct; one load for N concurrent calls,
   backoff on IdP errors and rejections with the defined behaviour inside the window, fallback only on
   `ServiceUnavailable`/`DeadlineExceeded` and never to a conditional caller — covered by deterministic tests
   (DoD #5566). The OIDC token cache stores only validated tokens, returns the remaining lifetime on a hit, applies
   compare-and-refresh by digest, and never substitutes the old token for a failed issuance (§5).
5. Both methods work through local and directory-resolved remote binding with equivalent security contexts; integration
   tests cover remote success, rejected credentials, unavailable and slow resolver, unauthorized workload, bearer
   adapter mapping, and the stock bootstrap of an OoP binary without a local resolver (DoD #5521, #5764).
   `authn-resolver/gear.gdl` declares `provide(AuthNResolverApi, …)` and is checked by Gearbox when it can load
   it; today Gearbox cannot parse `gts_publication(...)`, so the resolver and its three plugins are recorded as not
   GDL-validated (no Gearbox work in this change).
6. Public authn SDK types are `#[non_exhaustive]`/constructors; errors are canonical (#6275, authn part).
   A rejection is `200` with `outcome: rejected`; `401` means only that the calling workload failed authentication
   (REST tests). The HTTP table in §6.1 matches the listener, the Problems and the OpenAPI.
7. `MockAuthNResolver` is available under `test-util`; every consumer-side test double from the inventory is
   migrated; the SDK builds without the feature; the README shows registration and both operations (#5520).
8. OIDC `authenticate_result_cache_ttl` defaults to 30s, `0s` disables reuse. DESIGN, ADR-0008 and the `fresh`
   docs state the caching window and the revocation window separately. SDK `AuthNClientOptions` (ceiling and limits
   of the remote client): defaults, `with_options` in code; effective lifetime = `min(plugin, expires_at, SDK)` (tests).
9. `x-secctx-bin` is v1 byte-for-byte against golden bytes from `main`; the JSON context carries `expires_at`.
10. DESIGN.md (cache levels, the plugin rule for expensive operations, contracts, revocation window) and ADR-0008
    (per-hop validation in a remote topology, transport security of the AuthN hop) are updated;
    the SDK README describes the contract, the cache, `fresh`, `Rejected`, the remote bootstrap and the mock.
11. Secrets do not appear in Problem, Debug, spans, logs or mock diagnostics in any tested failure path, including
    JSON parse errors (ToolKit change) and OIDC internal DTOs.
12. Remote deployment requirements (TLS or trusted mesh, `require_tls` for consumers outside a mesh) are documented;
    a plaintext endpoint is refused when `require_tls` is set.

## Out of Scope (Deferred)

- #6005 multi-plugin composition — "not applicable" stays inside the resolver; a new wire outcome needs a client-first
  rollout.
- #6006 trusted client address — a future optional request field.
- #6273 ADR on production AuthN for OoP workers — possibly post factum.
- #3385 constant-time comparison in the static plugin — separately.
- #5643 token exchange (RFC 8693) — a future method; prerequisite: default-body support in `#[toolkit::contract]`
  codegen, verified by an old minimal impl compiling against the extended trait and returning `Unimplemented`.
- ADR-0005 `VerifiedPrincipal` — a future optional result field.
- #5505/#5507 principal type normalization; #6376/#4150 external IdPs (Okta).
- #5523 observability (name cache metrics compatibly; the catalog comes later).
- #6197 scoped `provides` in the framework; moving plugins into a separate process (#6198).
- #6171 `TokenProvider` trait; gRPC projection of AuthN.
- Narrowing first-party S2S tokens: today a first-party client maps to `["*"]` on every hop regardless of requested
  scopes; the S2S mapper (`s2s_oauth.claim_mapping`) can also differ from the inbound one, so identity and scopes of
  an exchange may differ from what the next hop maps from the same token. Unifying them needs a claim-mapping change
  (separate issue).
- `client_secret_basic` client authentication at the IdP in the OIDC plugin (RFC 6749 §2.3.1); today
  `client_secret_post` only.
- RFC 7662 Token Introspection endpoint for external resource servers that do not use the SDK (form-encoded
  `token`, `{"active": …}` response): a separate exposed adapter over the same contract, no contract change.
  `/authenticate` is deliberately not named `introspect`: it is not RFC 7662-compatible, it returns a mapped
  platform principal rather than token claims, and "introspection" already names the plugin-side IdP call for
  opaque tokens.
- #6106 `clients.consumes.<dep>.options` in the framework (assigned separately); after it, wire parsing of
  `options` → `AuthNClientOptions` into the resolving client.
- SDK cache layer for local binding (a per-consumer wrapper around the shared `LocalClient`, `wrap_local`) — after
  the decision on [#6106 (comment)](https://github.com/constructorfabric/gears-rust/issues/6106#issuecomment-7510242332).
- Resolver-level cache (shared by gears and replicas), L2 / external store (for example through `ClusterCacheApi`),
  S2S tokens shared between replicas. No contract change.
- Issuance rate limit at the resolver (per calling workload and in aggregate): compare-and-refresh bounds issuance
  per replica, not across the fleet.
- Cold-pod floor for short-lived tokens (§4 degraded mode): after delivering a token it cannot store, the SDK would
  send that token's digest on the next miss. SDK-only, no contract change.
- Replacing `deps = [authn_resolver]` with ordering derived from `#[consumes]` (follow-up in #6106).
- Plugin control of caching beyond `CachePolicy`: push invalidation of revoked tokens across processes,
  caching rejections beyond the S2S backoff window, cache keys that include request metadata (together with #6006).
- Two-phase migration of `x-secctx-bin` to v2.

## Open Questions

Defaults I assumed (correct them if you disagree):

1. REST paths: `/authn-resolver/v1/authenticate`, `/authn-resolver/v1/exchange-client-credentials`
   (kebab-case of the method name, like `/is-licensed`, `/acquire-lease` in neighbouring gears); the `security_context`
   field and the tagged `cache` (`max_age_ms` kept: millisecond durations match the other SDK DTOs) — §6.1.
2. The `RejectionReason` set: authenticate — `invalid`, `expired`; exchange — `invalid_client`, `invalid_scope`,
   `unauthorized_client`. No diagnostic text (do not disclose reasons, do not make probing easier). Whether to
   distinguish `revoked` from `invalid` — no by default.
3. `AuthNClientOptions` defaults — as in the §4 table; no config key until #6106.
4. Each gear in a remote process has its own SDK cache (its own resolving client); no per-process shared cache.
5. `AuthNResolverBearerAuthenticator` keeps its name and takes `Arc<dyn AuthNResolverApi>`.
6. Transport deadline maps to `DeadlineExceeded` (`504`), not `ServiceUnavailable`: it says what happened and the
   bearer adapter and the S2S fallback treat both alike.
7. Where the bootstrap helper runs (§6.2) — settled: in `post_init` of a small bridge gear that declares the
   `consumes` (the only hook after proxy wiring and before the middleware); exercised by the `authn_resolver` e2e
   suite; no production binary adopts it in this change.
