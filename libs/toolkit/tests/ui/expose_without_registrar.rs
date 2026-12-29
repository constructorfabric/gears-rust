use std::sync::Arc;

use toolkit::GearCtx;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::policy::PolicyStack;
use toolkit_security::SecurityContext;

// No `rest(...)`, so nothing generates its server.
#[toolkit::contract(gear = "quotes", version = "v1")]
pub trait QuotesApi: Send + Sync {
    #[idempotency(SafeRead)]
    async fn quote(&self, ctx: SecurityContext) -> Result<String, CanonicalError>;
}

#[toolkit::provides(contract = QuotesApi, local = quotes, expose = [rest])]
struct QuotesGear;

fn quotes(_ctx: &GearCtx, _policies: Arc<PolicyStack>) -> anyhow::Result<Arc<dyn QuotesApi>> {
    unimplemented!()
}

fn main() {}
