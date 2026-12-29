//! No route is generated, so the projection cannot expose one.

use toolkit_contract::contract;
use toolkit_security::SecurityContext;

#[contract(
    gear = "billing",
    version = "v1",
    rest(base_path = "/billing/v1", visibility = "exposed", server = manual)
)]
pub trait BillingApi: Send + Sync {
    #[idempotency(SafeRead)]
    #[get("/invoices/{id}")]
    async fn invoice(&self, ctx: SecurityContext, id: String) -> Result<String, std::io::Error>;
}

fn main() {}
