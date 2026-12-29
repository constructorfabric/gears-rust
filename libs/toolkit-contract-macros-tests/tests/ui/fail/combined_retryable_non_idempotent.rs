//! `#[retryable]` on a non-idempotent method would repeat its effect.

use toolkit_contract::contract;
use toolkit_security::SecurityContext;

#[contract(gear = "billing", version = "v1", rest(base_path = "/billing/v1"))]
pub trait BillingApi: Send + Sync {
    #[idempotency(NonIdempotentWrite)]
    #[post("/invoices")]
    #[retryable]
    async fn create(&self, ctx: SecurityContext, body: String) -> Result<String, std::io::Error>;
}

fn main() {}
