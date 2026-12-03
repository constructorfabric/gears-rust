# License Resolver

Main gear for license checks in Gears. Validates every check against the licensing contracts it declares, discovers a backend plugin via GTS types-registry, and delegates the lookup.

## Overview

The `cf-gears-license-resolver` gear provides:

- **Principal mapping** — Maps a principal subject (principal type + id) to the Subject contract type configured for its principal type or its nearest ancestor; an unmapped principal is not granted
- **Contract validation** — Resolves the Subject / Resource contract types from types-registry and validates the request against them (schemas + `admitted_subjects`) before anything else runs
- **Plugin discovery** — Finds license-resolver plugins via GTS types-registry, among the instances whose client is bound in this process
- **Registry** — Consumes `PlatformTypesRegistryApi` and `TypesRegistryApi` and does not link types-registry, so the registry may run in this process or in another. A tenant-plane check reads its contracts and principal type through `TypesRegistryApi` under the caller's context, and the caller gets the registry's 401 or 403 unchanged; a platform-plane check and plugin selection read through `PlatformTypesRegistryApi`. The runtime publishes the SDK's licensing base types and plugin spec before `init`
- **Vendor-based selection** — Selects a plugin by vendor and priority, memoized after the first resolution
- **Fail-closed semantics** — A non-conforming request, a missing plugin and an unreachable backend all yield an error; none of them can produce a granted decision
- **ClientHub and REST** — Registers `PlatformLicenseResolverApi` and `LicenseResolverApi` in ClientHub and hosts them at `POST /license-resolver/v1/platform/is-licensed` (service credential, platform services only) and `POST /license-resolver/v1/is-licensed` (bearer token, any authenticated principal, answers only about that principal)

This is a **main gear** — it holds no grant store and decides no licensing question. It validates *shape and compatibility* and routes; what the contract properties mean, and whether the pair is licensed, belong to the plugin.

## Architecture

```
Consumer Gear
    │  projects its domain objects into registered contract types
    ▼
PlatformLicenseResolverApi / LicenseResolverApi  (SDK contracts: ClientHub in process, REST from another process)
    │
    ▼
license-resolver gateway  (this crate — validates, then routes)
    │                         │
    │                         └─► types-registry: contract schemas + plugin instances
    ▼
LicenseResolverPluginClient  (SDK trait, scoped by GTS instance ID)
    │
    ▼
Plugin implementation  (holds the grant facts)
```

## Usage

```rust
use license_resolver_sdk::{
    IsLicensedRequest, LicenseResolverApi, PlatformIsLicensedRequest, PlatformLicenseResolverApi,
};
use toolkit_security::PlatformSecurityContext;

// A platform service names the tenant and the subject; here, the user of its request.
let platform = hub.get::<dyn PlatformLicenseResolverApi>()?;
// `PlatformIsLicensedRequest::new(tenant_id, subject, resource)` names any other subject.
let request = PlatformIsLicensedRequest::for_caller(&ctx, resource.clone());

if platform
    .is_licensed(PlatformSecurityContext::outbound_marker(), request)
    .await?
    .granted {
    // allow
}

// End-user form: the caller asks about itself, for example to show or hide a feature.
// The subject and the tenant come from `ctx`. A module that enforces a license checks
// the user of its request on the platform plane, as above.
let decision = hub
    .get::<dyn LicenseResolverApi>()?
    .is_licensed(ctx, IsLicensedRequest::new(resource))
    .await?;
```

A not-granted answer is `LicenseDecision { granted: false }`, not an error. Every error is a cannot-determine condition the caller must treat as not-granted — see the `LicenseResolverError` to `CanonicalError` mapping in the SDK.

## Validation

Each check resolves both contract types and reports **every** violation it finds, as `InvalidArgument` with one field violation each. The `reason` codes are published in `license_resolver_sdk::field`:

| `reason` | Rejected because |
|---|---|
| `CONTRACT_NOT_REGISTERED` | the contract type is not in types-registry |
| `CONTRACT_TYPE_MALFORMED` | the contract type is not a well-formed GTS type id |
| `CONTRACT_NOT_DERIVED` | the contract does not derive from the licensing base for its slot |
| `CONTRACT_ABSTRACT` | the contract type is abstract — a check names a derived contract |
| `SCHEMA_MISMATCH` | the contract object does not conform to its registered schema |
| `SUBJECT_NOT_ADMITTED` | the Subject contract is not in the Resource's `admitted_subjects` and does not derive from an entry |

Two properties of this are deliberate:

- **Validation precedes plugin selection.** An invalid check is refused whether or not a backend happens to be reachable — the refusal must not depend on one.
- **A violation is never a decision.** A mismatched pair reaching a backend would come back `granted: false`, turning a request-assembly bug into a licensing answer.

Structural validation runs against the contract's *effective* schema, so the base licensing envelope applies through the derived contract's `allOf` reference — the shape `#[gts_type_schema(base = LicenseResourceV1, …)]` emits. Declare contracts with that macro (see the SDK README) rather than hand-writing the schema.

## Configuration

```yaml
gears:
  license-resolver:
    config:
      vendor: "constructorfabric"   # selects the backend plugin
      principal_subject_types:      # principal type -> Subject contract type
        "gts.cf.core.identity.principal.v1~cf.core.identity.user.v1~": "gts.cf.core.lic.subj.v1~acme.lic.licensing.user.v1~"
        # legacy `subject_type` value, until the platform principal types are registered
        "user": "gts.cf.core.lic.subj.v1~acme.lic.licensing.user.v1~"
```

A principal type without an entry takes the entry of its nearest ancestor in types-registry. An exact entry applies to any value, including legacy ones such as `user` that types-registry does not know. A principal that is not mapped — no entry for its type or any ancestor, or no `subject_type` in the `SecurityContext` — gets `granted: false` with the diagnostic `reason: principal_not_mapped`, without validating the resource or calling the plugin. The mapped subject carries the principal id and empty `metadata`, so the target Subject contract must accept empty metadata.

## Telemetry

| Instrument | Type | Labels |
|---|---|---|
| `license_check` | Counter | `contract_type`, `vendor`, `outcome` |
| `license_check_duration_ms` | Histogram | none — resolver-side only, excludes backend compute |
| `license_validation_failure` | Counter | `violation_kind` |

Every label comes from a bounded set. `contract_type` carries a real type id only once validation has confirmed it is registered, and `unvalidated` otherwise: a caller-supplied id would let any caller grow the label space without limit. `violation_kind` is the resolver's own violation vocabulary plus `other`, so a reason a backend raised — which may carry request content — cannot widen it. The latency histogram carries no label at all: the latency target covers the whole surface, and a per-contract breakdown belongs in the span (`resource_contract`), where sampling bounds the cost.

## Writing a Plugin

Implement `LicenseResolverPluginClient` from `cf-gears-license-resolver-sdk`, publish a GTS instance derived from `LicenseResolverPluginSpecV1` through `gts_publication`, and in `init` bind the client to it with `bind_plugin_instances`. An instance registered through the legacy `TypesRegistryClient` lands only in an in-process registry's legacy catalogue, which the gateway does not read. Requests reaching a plugin already conform to a registered contract.

## Testing

```bash
cargo test -p cf-gears-license-resolver
```

## License

Apache-2.0
