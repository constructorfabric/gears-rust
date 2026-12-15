//! The default transport must be among the compiled ones.
pub mod sdk {
    pub trait PaymentApi: Send + Sync {}
}

#[toolkit::consumes(contract = sdk::PaymentApi, from = "payments", transports = [grpc])]
pub struct OrdersGear;

fn main() {}
