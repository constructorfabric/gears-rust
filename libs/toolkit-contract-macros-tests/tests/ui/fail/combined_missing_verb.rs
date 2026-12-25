//! `rest(...)` projects the whole contract: a method without a verb is an error.

use toolkit_contract::contract;
use toolkit_security::SecurityContext;

#[contract(gear = "billing", version = "v1", rest(base_path = "/billing/v1"))]
pub trait BillingApi: Send + Sync {
    #[idempotency(SafeRead)]
    async fn invoice(&self, ctx: SecurityContext, id: String) -> Result<String, std::io::Error>;
}

fn main() {}
