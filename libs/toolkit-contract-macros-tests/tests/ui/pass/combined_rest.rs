//! One declaration for a contract and its REST projection. The generated names
//! are those of a hand-written `BillingApiRest`, and the base trait stays an
//! ordinary trait: implementations and mocks see no HTTP metadata.

use std::sync::Arc;

use toolkit_contract::contract;
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

#[derive(Debug)]
pub struct Error;

impl From<TransportError> for Error {
    fn from(_: TransportError) -> Self {
        Self
    }
}

/// What the route sends for an invoice; the contract returns a `String`.
pub struct InvoiceDto(pub String);

impl From<String> for InvoiceDto {
    fn from(invoice: String) -> Self {
        Self(invoice)
    }
}

#[contract(
    gear = "billing",
    version = "v1",
    rest(
        base_path = "/billing/v1",
        require_full_coverage,
        operation_id_prefix = "billing.",
        tag = "Billing",
        openapi_docs,
        params(id = "Invoice id"),
        errors(400, 500),
        error_set(write, 400, 409, 500),
    )
)]
pub trait BillingApi: Send + Sync {
    /// Get an invoice
    #[idempotency(SafeRead)]
    #[get("/invoices/{id}")]
    #[exposed]
    #[rest(response_type = InvoiceDto)]
    async fn invoice(&self, ctx: &SecurityContext, id: &str) -> Result<String, Error>;

    #[idempotency(IdempotentWrite)]
    #[retryable]
    #[put("/invoices/{id}")]
    #[rest(errors(write), request = "The new total")]
    async fn set_total(
        &self,
        ctx: SecurityContext,
        id: String,
        total: String,
    ) -> Result<(), Error>;

    #[idempotency(NonIdempotentWrite)]
    #[post("/sweeps")]
    async fn sweep(&self, ctx: PlatformSecurityContext) -> Result<u32, Error>;
}

struct Local;

#[async_trait::async_trait]
impl BillingApi for Local {
    async fn invoice(&self, _ctx: &SecurityContext, id: &str) -> Result<String, Error> {
        Ok(id.to_owned())
    }
    async fn set_total(
        &self,
        _ctx: SecurityContext,
        _id: String,
        _total: String,
    ) -> Result<(), Error> {
        Ok(())
    }
    async fn sweep(&self, _ctx: PlatformSecurityContext) -> Result<u32, Error> {
        Ok(0)
    }
}

fn main() {
    let _: Arc<dyn BillingApi> = Arc::new(Local);

    let ir = billing_api_ir();
    let binding = billing_api_rest_http_binding();
    toolkit_contract::ir::validation::validate_http_binding(&ir, &binding).unwrap();
    let retried: Vec<_> = binding
        .methods
        .iter()
        .map(|m| (m.method_name.as_str(), m.retryable))
        .collect();
    assert_eq!(
        retried,
        [("invoice", true), ("set_total", true), ("sweep", false)]
    );
}
