//! `#[toolkit::provides]` needs a local factory when `transports` includes `local` (the default).

use toolkit_contract::provides;

#[allow(dead_code)]
pub trait FooApi: Send + Sync {}

#[allow(dead_code)]
#[provides(contract = FooApi)]
struct Provider;

fn main() {}
