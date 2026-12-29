# Directory SDK

Directory service SDK gear.

## Overview

The `cf-gears-system-sdk-directory` crate provides the service discovery contract used by system gears:

- `DirectoryClient` trait
- Types for registering and resolving service instances

## Registration and routing

Use `RegisterInstanceInfo::new` to create a registration attempt. Retain the
same attempt when retrying after an unknown outcome. Submit it with
`DirectoryClient::register_with_lease`. Keep the `RegistrationLease` from
`RegisterAck` and pass it to metadata updates,
heartbeats (including drain), and deregistration. ToolKit's `PresenceManager`
handles this lifecycle for runtime-managed registrations.

Directory-resolved endpoints carry a monotonic `route_valid_until` cutoff.
Honor it when caching or forwarding requests. The gRPC client measures the
wire response's `route_valid_for_ms` from request start.

### Replace a failed endpoint

After an endpoint fails, build an `EndpointExclusions` from the failed URIs
(1 to 16 absolute `http` or `https` URIs) and call
`resolve_rest_service_excluding` or `resolve_grpc_service_excluding`.

| Result | Meaning |
|---|---|
| `Ok(endpoint)` | The Directory applied the exclusions. The endpoint is serving and at another address. |
| `DirectoryNotFound` | There is no serving alternative. |
| `DirectoryUnavailable` | The directory is unreachable or could not evaluate the lookup. An alternative may exist. A later lookup can succeed, but the condition can last until an operator restores the directory. |
| `DirectoryScopeRequired` | Several gears share the gRPC service. Resolve it by [contract and scope](#scoped-contracts). |
| `DirectoryExclusionsUnsupported` | The implementation or server did not acknowledge the exclusions. |
| Any other error | The lookup failed. |

- Endpoints are compared by host and effective port. Scheme, path and spelling
  differences do not make a failed address a new one.
- Unlike ordinary lookups, filtered lookups never fall back to a `Registered`
  or `Quarantined` instance.
- Only `Ok` can support a decision to send a request again. Do not replace a
  failed filtered lookup with an ordinary one for that purpose.
- Static endpoints are not resolved through the Directory, so exclusions do
  not affect them.

On the wire these are `exclude_uris` and `exclusions_applied` on the two
resolve RPCs. A server without support ignores the request field and leaves the
acknowledgement unset. The gRPC client then returns
`DirectoryExclusionsUnsupported`. Ordinary lookups work between old and new
peers in both directions. A custom `DirectoryClient` keeps compiling and
reports filtered lookups as unsupported until it overrides both methods.

## Scoped contracts

Several gears can publish one contract, each for its own scope, such as a GTS
plugin ID. A consumer that does not know the gear name looks the scope up:

```rust,ignore
let source = ScopedContract::new("bss.ledger.RateProvider.v1", "gts:<instance ID>")?;
let target = source
    .resolve(
        directory.as_ref(),
        ScopedTransport::Grpc { service_name: "bss.ledger.v1.RateProvider" },
    )
    .await?;
```

`resolve` makes one directory request and returns the only serving target.
Otherwise it fails with one of these errors:

| Error | Meaning |
|---|---|
| `DirectoryNotFound` | There is no serving target. The message says whether any instance matched the contract and scope. |
| `DirectoryAmbiguousTarget` | Several targets are serving. `targets` lists them. |
| `DirectoryUnavailable` | The directory is unreachable or cannot evaluate its leases now. A provider may exist. A later lookup can succeed, but the condition can last until an operator restores the directory. |
| `DirectoryUnsupported` | The directory does not have this lookup. |

A publisher adds `source.labels()` to its registration, and the directory must
[allow the claim](../../../../gears/system/service-discovery/README.md#scoped_contracts).
`resolve_grpc_service` fails with `DirectoryScopeRequired` for a shared service.

Custom `DirectoryClient` implementations report `DirectoryUnsupported` from
`resolve_instances` unless they override it. A wrapper needs to forward it.

## Migration

Upgrade Directory replicas, SDK or protobuf clients, workers, and routing
consumers together. Callers need to supply the create session ID and carry the
returned lease on later mutations. Update custom routing consumers to enforce
the route cutoff. See the [Directory protocol changes](../../../../docs/arch/toolkit-oop/ADR/0011-cpt-cf-adr-directory-persistence-and-replication.md#protocol-changes).

## Features

- `grpc`: gRPC support (generated code + transport helpers)

## License

Licensed under Apache-2.0.
