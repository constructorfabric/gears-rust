//! A local factory nothing calls: `transports` excludes `local` (a gRPC-only provider).

use toolkit_contract::provides;

#[allow(dead_code)]
pub trait FooApi: Send + Sync {}

#[allow(dead_code)]
#[provides(contract = FooApi, local = make, transports = [grpc])]
struct Provider;

fn main() {}
