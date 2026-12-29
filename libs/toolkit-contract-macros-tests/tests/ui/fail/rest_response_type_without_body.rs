//! `response_type` replaces a response body, and this method has none.

use toolkit_contract::contract;
use toolkit_security::SecurityContext;

pub struct InvoiceDto;

#[contract(gear = "billing", version = "v1", rest(base_path = "/billing/v1"))]
pub trait BillingApi: Send + Sync {
    #[idempotency(IdempotentWrite)]
    #[delete("/invoices/{id}")]
    #[rest(response_type = InvoiceDto)]
    async fn delete(&self, ctx: SecurityContext, id: String) -> Result<(), std::io::Error>;
}

fn main() {}
