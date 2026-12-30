# Tenant Resolver quickstart

Run the resolver with the static tenant tree from [the local configuration](../../../config/oop-tenant-resolver.yaml).
The six reads in `PlatformTenantResolverApi` are internal. Call the resolver directly with a workload token.

## Start the services

From the repository root, start flight-control for the directory and Types Registry.

```bash
cargo run -p cf-gears-flight-control -- --config config/oop-flight-control.yaml run
```

In a second terminal, start the dedicated resolver.

```bash
TOOLKIT_DIRECTORY_ENDPOINT=http://127.0.0.1:50051 \
  cargo run -p cf-gears-tenant-resolver --features oop_module --bin tenant-resolver-oop \
    -- --config config/oop-tenant-resolver.yaml
```

## Read the root tenant

In another terminal, use the test credential from the local configuration on loopback only.

```bash
curl -fsS -H 'X-ToolKit-Internal-Token: oop-e2e-internal-token' \
  http://127.0.0.1:9096/tenant-resolver/v1/platform/root-tenant | python3 -m json.tool
```

The static plugin returns the configured root.

```json
{
    "tenant": {
        "id": "00000000-0000-4000-8000-00000000c001",
        "name": "tr-e2e-root",
        "status": "active",
        "self_managed": false
    }
}
```

See the [REST endpoints](docs/DESIGN.md#33-api-contracts) for hierarchy queries, filters and paging.
