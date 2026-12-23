//! Inbound routes are served by the in-process implementation.

use toolkit_contract::provides;

#[provides(contract = sdk::BillingApi, transports = [rest], expose = [rest])]
pub struct BillingGear;

fn main() {}
