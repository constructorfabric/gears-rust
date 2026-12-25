//! Streaming routes are not generated, so a streaming method needs a manual
//! server.

use toolkit_contract::contract;
use toolkit_security::SecurityContext;

#[contract(gear = "billing", version = "v1", rest(base_path = "/billing/v1"))]
pub trait BillingApi: Send + Sync {
    #[idempotency(SafeRead)]
    #[streaming]
    #[get("/events")]
    fn events(&self, ctx: SecurityContext) -> Result<String, std::io::Error>;
}

fn main() {}
