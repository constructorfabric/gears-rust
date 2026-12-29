//! A combined declaration with a manual server may stream. The base contract
//! keeps the open shape and drops the wire framing.

use toolkit_contract::contract;
use toolkit_contract::ir::binding::StreamFraming;
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_security::SecurityContext;

#[derive(Debug)]
pub struct Error;

impl From<TransportError> for Error {
    fn from(_: TransportError) -> Self {
        Self
    }
}

#[contract(
    gear = "billing",
    version = "v1",
    rest(base_path = "/billing/v1", server = manual)
)]
pub trait BillingApi: Send + Sync {
    #[idempotency(SafeRead)]
    #[streaming]
    #[get("/events")]
    fn events(&self, ctx: SecurityContext) -> Result<String, Error>;

    #[idempotency(NonIdempotentWrite)]
    #[streaming(multipart_mixed, open = fallible)]
    #[post("/exports")]
    async fn export(&self, ctx: SecurityContext, format: String) -> Result<String, Error>;
}

fn main() {
    let binding = billing_api_rest_http_binding();
    let framing: Vec<_> = binding
        .methods
        .iter()
        .map(|m| (m.stream_framing, m.retryable))
        .collect();
    assert_eq!(
        framing,
        [
            (StreamFraming::ServerSentEvents, false),
            (StreamFraming::MultipartMixed, false)
        ]
    );
}
