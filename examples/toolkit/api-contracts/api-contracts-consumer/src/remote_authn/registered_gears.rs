// Link the gears whose `#[toolkit::gear]` inventory registrations must be
// present in this OoP binary: the consumer gear and the authn-bridge gear, both in
// this crate's library (the bridge behind `oop_remote_authn`). Deliberately no
// authn-resolver, plugin or types-registry: bearers are checked by the remote
// resolver.
#![allow(unused_imports)]

use cf_api_contracts_consumer as _;
