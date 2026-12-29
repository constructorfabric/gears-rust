//! Generated REST server of a contract, looked up by the contract type.

use std::sync::Arc;

use axum::Router;
use toolkit_contract::ir::binding::HttpBindingIr;

use crate::api::OpenApiRegistry;

/// A contract whose REST server is generated.
///
/// `#[toolkit::contract(..., rest(...))]` implements it for `dyn Contract`
/// under the SDK's `rest-server` feature, and
/// `#[toolkit::provides(..., expose = [rest])]` finds the server through it.
/// Not written by hand: a contract with a manual server names its registrar
/// with `rest_registrar` on the provider.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no generated REST server",
    label = "`expose = [rest]` needs a REST server for this contract",
    note = "declare the contract with `#[toolkit::contract(..., rest(base_path = \"...\"))]` and \
            enable the `rest-server` feature of its SDK crate",
    note = "for a standalone `#[toolkit::rest_contract]` projection or `server = manual`, name a \
            registrar: `rest_registrar = path::to::register_fn`"
)]
pub trait RestRegistrar: 'static {
    /// The operations [`register_routes`](Self::register_routes) adds.
    fn http_binding() -> HttpBindingIr;

    /// Add the generated routes over `service`.
    fn register_routes(service: Arc<Self>, router: Router, openapi: &dyn OpenApiRegistry)
    -> Router;
}
