# AuthN Resolver

Authentication for Gears: turns a bearer token into a validated `SecurityContext`, and
exchanges a gear's client credentials for a service context.

## Overview

The authorization design is in [DESIGN.md](../../../docs/arch/authorization/DESIGN.md).
Splitting authentication and authorization into separate resolvers is
[ADR-0002](../../../docs/arch/authorization/ADR/0002-split-authn-authz-resolvers.md); the
minimalist interface is
[ADR-0003](../../../docs/arch/authorization/ADR/0003-authn-resolver-minimalist-interface.md);
per-hop validation in an out-of-process topology is
[ADR-0008](../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md).

The resolver is an integration point: it selects a vendor plugin through the Types
Registry and delegates to it. Token validation and credential exchange live in the
plugin. Requirements are in [docs/PRD.md](docs/PRD.md), the design in
[docs/DESIGN.md](docs/DESIGN.md).

## Crates

| Crate | What it holds |
|---|---|
| [`authn-resolver-sdk`](authn-resolver-sdk/) | The consumer contract `AuthNResolverApi` and the plugin contract `AuthNResolverPluginBackend`, the wire models, the REST client with the SDK cache, `ServiceCredentials`, the bearer adapter and test doubles. |
| [`authn-resolver`](authn-resolver/) | The resolver gear: plugin selection, the in-process client and, in the remote AuthN role, the internal REST routes. |
| [`plugins/static-authn-plugin`](plugins/static-authn-plugin/) | Config-based identities, for development and tests. |
| [`plugins/oidc-authn-plugin`](plugins/oidc-authn-plugin/) | JWT validation against an OIDC provider, and client-credentials exchange at its token endpoint. |
| [`plugins/firebase-authn-plugin`](plugins/firebase-authn-plugin/) | Firebase ID tokens. |

## Public API

`AuthNResolverApi` (in ClientHub):

- `authenticate(ctx, AuthenticationRequest)` returns `AuthenticationOutcome`:
  `Authenticated` with the identity, a cache policy and an optional exchanged
  `access_token`, or `Rejected` with a reason.
- `exchange_client_credentials(ctx, ClientCredentialsRequest)` returns
  `ClientCredentialsOutcome`: `Issued` with the service identity and its access token, or
  `Rejected`.

A rejection is an outcome; a `CanonicalError` means only that the call failed. Usage,
the out-of-process client and its cache, `ServiceCredentials`, the bearer adapter and
test doubles: [SDK README](authn-resolver-sdk/README.md). Configuration, the plugin
catalogue and the REST surface: [resolver README](authn-resolver/README.md).

## Topologies

- **In process.** A host that runs the resolver gear gets its local client from
  ClientHub; every call reaches the plugin, which decides what it reuses.
- **Remote.** A host without the resolver declares
  `#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]`
  and discovers the remote resolver (`rest.enabled: true`) through the directory. The
  SDK caches results per the plugin's cache policy. `publish_bearer_authenticator`
  makes that client the host's bearer authenticator. The e2e suite
  [`testing/e2e/suites/authn_resolver`](../../../testing/e2e/suites/authn_resolver/)
  runs this topology with a dedicated resolver process.

## Usage with API Gateway

The API Gateway consumes `AuthNResolverApi` directly
(`#[toolkit::consumes(... from = "authn-resolver")]`) and authenticates every tenant
request at the edge. Out-of-process gears re-validate the forwarded bearer through the
bearer adapter (`DynBearerAuthenticator`). With `auth_disabled: true` in the gateway
config a default `SecurityContext` is injected without calling the resolver (development
only).
