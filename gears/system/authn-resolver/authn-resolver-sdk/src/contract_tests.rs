use toolkit_contract::ir::contract::Idempotency;

use super::*;

fn idempotency_of(ir: &toolkit_contract::ir::contract::ContractIr, method: &str) -> Idempotency {
    ir.methods
        .iter()
        .find(|m| m.name == method)
        .unwrap_or_else(|| panic!("no method {method}"))
        .idempotency
}

#[test]
fn the_api_ir_carries_both_idempotency_values() {
    let ir = auth_n_resolver_api_ir();
    assert_eq!(ir.gear, "authn-resolver");
    assert_eq!(ir.version, "v1");
    assert_eq!(ir.methods.len(), 2);
    assert_eq!(idempotency_of(&ir, "authenticate"), Idempotency::SafeRead);
    assert_eq!(
        idempotency_of(&ir, "exchange_client_credentials"),
        Idempotency::NonIdempotentWrite
    );
}

#[test]
fn the_backend_ir_mirrors_the_api() {
    let ir = auth_n_resolver_plugin_backend_ir();
    assert_eq!(idempotency_of(&ir, "authenticate"), Idempotency::SafeRead);
    assert_eq!(
        idempotency_of(&ir, "exchange_client_credentials"),
        Idempotency::NonIdempotentWrite
    );
}
