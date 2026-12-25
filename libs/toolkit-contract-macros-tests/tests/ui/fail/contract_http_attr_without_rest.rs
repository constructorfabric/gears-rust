//! An HTTP mapping on a contract that declares no REST projection.

use toolkit_contract::contract;
use toolkit_security::SecurityContext;

#[contract(gear = "billing", version = "v1")]
pub trait BillingApi: Send + Sync {
    #[idempotency(SafeRead)]
    #[get("/invoices/{id}")]
    async fn invoice(&self, ctx: SecurityContext, id: String) -> Result<String, std::io::Error>;
}

fn main() {}
