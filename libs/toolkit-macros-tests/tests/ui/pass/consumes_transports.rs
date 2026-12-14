//! `transports = [rest, grpc]` compiles a resolving client per transport; the
//! generated wire fn type-checks against both.
use std::sync::Arc;

pub mod sdk {
    use std::sync::Arc;

    pub trait PaymentApi: Send + Sync {}

    macro_rules! resolving_client {
        ($name:ident) => {
            pub struct $name;
            impl toolkit::discovery::ConsumedClient for $name {
                type Options = toolkit::discovery::NoClientOptions;
                fn parse_options(
                    options: &toolkit::discovery::ClientOptions<'_>,
                ) -> Result<Self::Options, toolkit::discovery::ClientOptionsError> {
                    toolkit::discovery::NoClientOptions::accept(options)
                }
                fn build(
                    _: Arc<dyn toolkit::discovery::EndpointResolver>,
                    _: &'static str,
                    _: toolkit::contract_support::wiring::ClientTuning,
                    _: Self::Options,
                ) -> Self {
                    Self
                }
            }
            impl PaymentApi for $name {}
        };
    }

    resolving_client!(PaymentApiRestResolvingClient);
    resolving_client!(PaymentApiGrpcResolvingClient);

    impl PaymentApiGrpcResolvingClient {
        pub const GRPC_SERVICE: &'static str = "payments.v1.PaymentApi";
    }
}

#[toolkit::consumes(contract = sdk::PaymentApi, from = "payments", transports = [rest, grpc])]
pub struct OrdersGear;

fn main() {
    let hub = toolkit::ClientHub::new();
    let input = toolkit::discovery::WireInput::new(
        Arc::new(toolkit::discovery::NullEndpointResolver),
        toolkit::contract_support::wiring::ClientTuning::default(),
    )
    .with_transport(toolkit::discovery::RemoteTransport::Grpc);
    let outcome = __toolkit_wire_payment_api_from_payments(&hub.for_gear("orders"), input).unwrap();
    assert_eq!(
        outcome,
        toolkit::discovery::WireOutcome::RemoteGrpc {
            service: "payments.v1.PaymentApi"
        }
    );
}
