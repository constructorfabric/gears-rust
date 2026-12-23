//! Authentication belongs to the manual route.

use toolkit_contract::contract;
use toolkit_security::SecurityContext;

#[contract(
    gear = "billing",
    version = "v1",
    rest(base_path = "/billing/v1", server = manual)
)]
pub trait BillingApi: Send + Sync {
    #[idempotency(SafeRead)]
    #[anonymous]
    #[get("/invoices/{id}")]
    async fn invoice(&self, ctx: SecurityContext, id: String) -> Result<String, std::io::Error>;
}

fn main() {}
