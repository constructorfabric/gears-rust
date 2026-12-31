# cf-gears-toolkit-gateway

The gateway-provider abstraction for ToolKit Out-of-Process (OoP) edge routing.

This crate defines the `GatewayProvider` trait — the interface the OoP bootstrap
uses to register a gear's **exposed** routes with an edge gateway — together with
the typed inputs it accepts (`GearName`, `OpenApiSpec`, `Endpoint`) and its error
type (`GatewayError`).

It is a **leaf** crate by design: it does **not** depend on `cf-gears-toolkit`,
so both `cf-gears-toolkit` (the OoP bootstrap) and the `api-gateway` gear can
depend on it without introducing a dependency cycle.

## Route visibility

A provider exposes only the operations a gear marks **exposed** on the visibility
axis. `cf-gears-toolkit` emits this as the `x-toolkit-visibility: exposed` OpenAPI
vendor extension (from `OperationSpec.exposed`); this crate mirrors that
well-known key as the `API_VISIBILITY_EXTENSION` constant so it needs no
dependency on `cf-gears-toolkit`.

## Credential header

A route is bearer-only at the edge unless its effective OpenAPI `security` offers an `apiKey` scheme in the
`x-api-key` header as an alternative of its own (`[{bearerAuth: []}, {apiKeyAuth: []}]`). The edge then also
accepts the tenant credential from that header (`RouteTemplate::credential_header`). A scheme combined with
another one in the same alternative does not count, nor does any other header name.

## Status

Unstable. The `GatewayProvider` trait may change in a minor release while the OoP
gateway story stabilizes.
