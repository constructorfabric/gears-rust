# AuthN Resolver

Main gear for authentication in Gears. Discovers AuthN plugins via GTS types-registry and routes token validation to the selected plugin.

## Overview

The `cf-gears-authn-resolver` gear provides:

- **Plugin discovery** — Finds AuthN plugins via GTS types-registry
- **Vendor-based selection** — Selects plugin by vendor and priority
- **Token validation routing** — Delegates bearer token authentication to the active plugin
- **ClientHub integration** — Registers `AuthNResolverApi` (and a `DynBearerAuthenticator` over it) for inter-gear use
- **Remote AuthN role** — With `rest.enabled: true`, serves the contract over REST for consumers in other processes

This is a **main gear** — it contains no authentication logic itself. All operations are delegated to the active plugin (e.g., `cf-gears-static-authn-plugin` for development, or a custom OIDC/JWT implementation).

## Architecture

```
API Gateway (middleware)
    │
    ▼
AuthNResolverApi  (SDK contract, registered in ClientHub)
    │
    ▼
authn-resolver gateway  (this crate — discovers & routes)
    │
    ▼
AuthNResolverPluginBackend  (SDK trait, scoped by GTS instance ID)
    │
    ▼
Plugin implementation  (validates tokens, returns SecurityContext)
```

## Plugin catalogue

The resolver and its plugins use `PlatformTypesRegistryApi`, wired by their `gts_publication(...)`
publication capability. None depends on the registry gear crate or declares it in `deps`.

- The resolver and plugins are application gears. `gts_publication(...)` declares the resolver's SDK
  schemas and the plugins' configured instances; runtime publication precedes application `init`.
- Plugins build and bind their scoped `AuthNResolverPluginBackend` in `init`, after admission.
  Refusal or publication-budget expiry prevents application initialization.
- The first `authenticate` or `exchange_client_credentials` call that needs a plugin lists
  the platform catalogue and selects the locally bound plugin with the lowest priority value
  for the configured vendor. Both operations share the selected ID. Each lookup has a 30 s
  budget. If selection fails, the next call tries again.
- Publication uses the local platform API or a remote endpoint with platform credentials.
  An embedded full registry needs a database even in a resolver-only `auth_disabled` host;
  the resolver itself publishes its plugin specification.

## Usage

API Gateway and the ToolKit bearer adapter both use the SDK's `bearer::authenticate_bearer`.
Other gears can use the published `DynBearerAuthenticator` or call the contract directly.

```rust
use authn_resolver_sdk::{AuthNResolverApi, AuthenticationRequest};
use toolkit_security::PlatformSecurityContext;

let authn = hub.get::<dyn AuthNResolverApi>()?;
let request = AuthenticationRequest::new(token);
let presented = request.bearer_token.clone();
let result = authn
    .authenticate(PlatformSecurityContext::outbound_marker(), request)
    .await? // the call failed: never a rejection, never anonymity
    .into_result()?; // Rejected -> Unauthenticated
let ctx = result.security_context(presented.as_secret())?;
```

See the SDK README for outcomes, `fresh`, client credentials and the out-of-process client.

## Configuration

```yaml
gears:
  authn-resolver:
    config:
      vendor: constructorfabric  # selects the plugin: this vendor, lowest priority
      rest:
        enabled: false        # true: enable the remote AuthN role (below)
        max_body_bytes: 65536 # Per request on both routes. Set 1 to 1048576 bytes.
                              # Enabling REST raises the minimum to 32801 bytes
                              # to fit the largest SDK bearer request.
```

Plugin selection uses GTS registration. To link the development plugin, enable `static-authn`
on `cf-gears-example-server` or `cf-gears-flight-control` and set `static-authn-plugin.config.mode`
under `gears`. The standalone `oop_module` build of this crate already links that plugin.

Plugin selection is lazy in both modes. `rest.enabled` controls route registration
and directory advertisement only. A healthy endpoint can still return `503` if no
bound plugin matches the configured vendor. Verify the deployment with an authenticated
request that exercises the plugin.

## REST surface (remote AuthN role)

With `rest.enabled: true` the gear serves, at internal visibility (a valid internal token, never
a user bearer; both together are refused with `401 MIXED_CREDENTIALS`):

| Route | Answers |
|---|---|
| `POST /authn-resolver/v1/authenticate` | `200` with `authenticated` or `rejected` |
| `POST /authn-resolver/v1/exchange-client-credentials` | `200` with `issued` or `rejected` |

A rejected token or rejected credentials is a `200 rejected`, not an error; so is a token above
16 KiB or with a C0 control byte (`0x00`-`0x1F`), refused before the plugin. Failures are
canonical Problems carrying no backend text: `400`, `401`, `413` (body over `max_body_bytes`),
`415`, `422`, `501` (the plugin does not support the exchange), `503` (plugin or IdP
unavailable, retryable), `500` (anything else, including an unusable plugin success). Every
answer of the route handlers (`200` and their Problems) is `Cache-Control: no-store`; a `401`
from the outer auth middleware carries no credentials and is not covered. The presented bearer
is never echoed back.

It also advertises itself in the directory under `authn-resolver`, so consumers without a local
resolver reach it through `AuthNResolverApiRestResolvingClient`. A dedicated process or Flight Control
can host the [remote role](../docs/DESIGN.md#38-deployment-topology). With `rest.enabled: false`
(the default), the resolver mounts no routes and makes no directory announcement.
A `clients.provides` REST wiring of its own contract is refused at boot: the routes would call
themselves.

## Writing a Plugin

Implement `AuthNResolverPluginBackend` from `cf-gears-authn-resolver-sdk` and register it with a GTS
instance ID derived from the `AuthNResolverPluginSpecV1` schema; see the
[SDK README](../authn-resolver-sdk/README.md#implementing-a-plugin).

## Testing

```bash
cargo test -p cf-gears-authn-resolver
```

## License

Apache-2.0
