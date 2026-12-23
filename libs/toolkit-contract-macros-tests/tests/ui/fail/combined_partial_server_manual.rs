//! The combined form has one server: a single method cannot opt out.

use toolkit_contract::contract;
use toolkit_security::SecurityContext;

#[contract(gear = "billing", version = "v1", rest(base_path = "/billing/v1"))]
pub trait BillingApi: Send + Sync {
    #[idempotency(SafeRead)]
    #[get("/invoices/{id}")]
    #[server_manual]
    async fn invoice(&self, ctx: SecurityContext, id: String) -> Result<String, std::io::Error>;
}

fn main() {}
