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

## Migration

Upgrade Directory replicas, SDK or protobuf clients, workers, and routing
consumers together. Callers need to supply the create session ID and carry the
returned lease on later mutations. Update custom routing consumers to enforce
the route cutoff. See the [Directory protocol changes](../../../../docs/arch/toolkit-oop/ADR/0011-cpt-cf-adr-directory-persistence-and-replication.md#protocol-changes).

## Features

- `grpc`: gRPC support (generated code + transport helpers)

## License

Licensed under Apache-2.0.
