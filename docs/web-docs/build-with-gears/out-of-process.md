---
title: Run a gear out-of-process
description: Run a gear as a separate gRPC service behind the same SDK trait, selected by configuration.
sidebar:
  label: Run a gear out-of-process
  order: 10
---

A gear can run **in the host process** (resolved through `ClientHub` as a direct call) or
**out-of-process** as its own gRPC service. Consumers are unaffected: they call the same SDK
trait, and configuration decides which backend `ClientHub` hands back. This guide follows the
`calculator` example (`examples/oop-gears/calculator/`). The calculator does not use the caller's
identity; the client and server snippets below add what a gear that acts for the caller needs.

## The contract is still the SDK trait

Nothing changes about the public contract — it's an ordinary SDK trait:

```rust title="calculator-sdk/src/api.rs"
#[async_trait]
pub trait CalculatorClientV1: Send + Sync {
    async fn add(&self, ctx: &SecurityContext, a: i64, b: i64) -> Result<i64, CalculatorError>;
}
```

## Define the proto and generate code

The wire protocol is a `.proto`, compiled at build time with `tonic-prost-build`:

```protobuf title="calculator-sdk/proto/oop/calculator/v1/accum.proto"
syntax = "proto3";
package oop.calculator.v1;

service CalculatorService {
  rpc Add(AddRequest) returns (AddResponse);
}
message AddRequest  { int64 a = 1; int64 b = 2; }
message AddResponse { int64 sum = 1; }
```

```rust title="calculator-sdk/build.rs"
fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(&["proto/oop/calculator/v1/accum.proto"], &["proto"])?;
    Ok(())
}
```

## Implement the gRPC client (a backend for the SDK trait)

The SDK provides a gRPC client that implements `CalculatorClientV1`. Across a process boundary the
caller's identity travels only as its bearer token, which the receiving gear re-validates. The client
attaches the bearer with `attach_bearer`:

```rust
#[async_trait]
impl CalculatorClientV1 for CalculatorGrpcClient {
    async fn add(&self, ctx: &SecurityContext, a: i64, b: i64) -> Result<i64, CalculatorError> {
        let mut request = tonic::Request::new(AddRequest { a, b });
        attach_bearer(request.metadata_mut(), ctx)          // caller's bearer → `authorization`
            .map_err(|e| CalculatorError::Internal(e.to_string()))?;
        let resp = self.inner.clone().add(request).await.map_err(|s| match s.code() {
            tonic::Code::Unauthenticated => CalculatorError::Unauthorized(s.message().to_string()),
            _ => CalculatorError::Transport(s.message().to_string()),
        })?;
        Ok(resp.into_inner().sum)
    }
}
```

:::caution[Do not send the `SecurityContext` itself]
`attach_secctx` / `extract_secctx` carry an unsigned `x-secctx-bin` blob without the bearer: whoever
sends it chooses the subject and the tenant. They are for in-process gRPC metadata only (Profile 1), never
for a call to another process (`docs/arch/toolkit-oop/DESIGN.md`, ADR `cpt-cf-adr-two-plane-auth`).
:::

A small `wire_client` helper resolves the service endpoint via the directory and registers
the gRPC client under the SDK trait — the mirror image of an in-process `register`:

```rust title="calculator-sdk/src/wiring.rs"
pub async fn wire_client(hub: &ClientHub, resolver: &dyn DirectoryClient) -> Result<()> {
    let endpoint = resolver.resolve_grpc_service(SERVICE_NAME).await?;
    let client = CalculatorGrpcClient::connect(&endpoint.uri).await?;
    hub.register::<dyn CalculatorClientV1>(Arc::new(client));
    Ok(())
}
```

## Serve the gRPC side (the gear)

The gear declares the `grpc` capability and registers its tonic service with grpc-hub, which serves it
behind the hub's internal-auth layer. The gear does not start a tonic server of its own:

```rust
#[toolkit::gear(name = "calculator", capabilities = [grpc])]
pub struct CalculatorGear;

#[async_trait]
impl GrpcServiceCapability for CalculatorGear {
    async fn get_grpc_services(&self, ctx: &GearCtx) -> Result<Vec<RegisterGrpcServiceFn>> {
        let service = ctx.client_hub().get::<Service>()?;
        let authn = ctx.client_hub().get::<dyn AuthNResolverClient>()?;
        let authenticator = DynBearerAuthenticator::new(AuthNResolverBearerAuthenticator::new(authn));
        let svc = CalculatorServiceServer::new(CalculatorServiceImpl::new(service, authenticator));
        Ok(vec![RegisterGrpcServiceFn {
            service_name: SERVICE_NAME,
            register: Box::new(move |routes| { routes.add_service(svc.clone()); }),
        }])
    }
}
```

grpc-hub checks only the platform-plane internal token; it does not authenticate the caller's bearer.
A service that acts for the caller re-validates the bearer itself and takes the subject and the tenant
from the result. The registration above takes the AuthN resolver from the gear's `ClientHub`, so the
gear's process must run it. Unlike the calculator example, the server keeps the authenticator, and the
domain method takes the caller's context:

```rust
pub struct CalculatorServiceImpl {
    service: Arc<Service>,
    authenticator: DynBearerAuthenticator,
}

impl CalculatorServiceImpl {
    pub fn new(service: Arc<Service>, authenticator: DynBearerAuthenticator) -> Self {
        Self { service, authenticator }
    }
}

// The domain service: `pub fn add(&self, ctx: &SecurityContext, a: i64, b: i64) -> i64`

#[tonic::async_trait]
impl CalculatorService for CalculatorServiceImpl {
    async fn add(&self, request: Request<AddRequest>) -> Result<Response<AddResponse>, Status> {
        let token = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| Status::unauthenticated("missing bearer"))?;
        let ctx = self
            .authenticator
            .authenticate(token)
            .await
            .map_err(|e| match e {
                AuthNError::InvalidToken => Status::unauthenticated("invalid bearer"),
                AuthNError::Unavailable => Status::unavailable("authentication unavailable"),
                // `AuthNError` is `#[non_exhaustive]`: anything else is not the caller's fault.
                _ => Status::internal("authentication failed"),
            })?;
        let req = request.into_inner();
        Ok(Response::new(AddResponse {
            sum: self.service.add(&ctx, req.a, req.b),
        }))
    }
}
```

A hub with `internal_auth` must run with `internal_auth_enforcement: permissive` for such a service,
because a tenant-plane call carries the bearer and no internal token. grpc-hub accepts `permissive` only
on a loopback, UDS, Windows named-pipe or `none` listener: on a network address it refuses to start
without `required` enforcement, unless `allow_unauthenticated_tcp` is set. That setting is for development only: with it
the hub starts on a network address under `permissive` enforcement and only logs a warning. See
[the OoP gRPC guide](https://github.com/constructorfabric/gears-rust/blob/main/docs/toolkit_unified_system/09_oop_grpc_sdk_pattern.md#provider)
for what that implies. The `api-contracts` example
(`examples/toolkit/api-contracts/api-contracts/src/grpc_gear.rs`) runs this setup.

## Run as a separate process

An out-of-process gear has its own binary that boots via `run_oop_with_options` — it
self-registers with the directory and runs the normal gear lifecycle:

```rust title="calculator/src/main.rs"
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let opts = OopRunOptions { gear_name: "calculator".into(), ..Default::default() };
    run_oop_with_options(opts).await
}
```

## Switch modes with configuration

The deployment shape is a config decision, not a code change. Selecting `runtime.type: oop`
runs the gear out-of-process; the consumer's `ClientHub` lookup is identical either way.

```yaml
gears:
  calculator:
    runtime:
      type: oop
```

:::note[Directory & discovery]
Out-of-process gears find each other through a directory service (the gRPC hub). The example
ships a master config (`config/oop-example-master.yaml`) wiring the gateway, gRPC hub, and
orchestrator; custom discovery backends are an advanced topic the example doesn't cover.
:::

## See also

- [Gears & composition](../../concepts/gears-and-composition/) — in-process vs out-of-process.
- Full code: `examples/oop-gears/calculator/`.
