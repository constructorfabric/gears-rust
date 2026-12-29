//! REST projection of [`PaymentApiV2`](crate::contract_v2::PaymentApiV2), under
//! the path it had as a trait of its own. It is declared with the contract, in
//! [`crate::contract_v2`].

pub use crate::contract_v2::{PaymentApiV2Rest, payment_api_v2_rest_http_binding};

#[cfg(feature = "rest-client")]
pub use crate::contract_v2::{PaymentApiV2RestClient, PaymentApiV2RestResolvingClient};

#[cfg(feature = "rest-server")]
pub use crate::contract_v2::{
    register_payment_api_v2_rest_routes, register_payment_api_v2_rest_routes_with,
};
