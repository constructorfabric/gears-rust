use toolkit_contract::ir::validation::validate_http_binding;

use crate::{task_engine_api_ir, task_engine_api_rest_http_binding};

#[test]
fn every_method_of_the_contract_has_a_route() {
    let contract = task_engine_api_ir();
    let binding = task_engine_api_rest_http_binding();

    assert_eq!(contract.methods.len(), 30);
    assert_eq!(binding.methods.len(), contract.methods.len());
    if let Err(errors) = validate_http_binding(&contract, &binding) {
        panic!("the binding does not fit the contract: {errors:?}");
    }
}

#[test]
fn the_contract_is_owned_by_the_engine() {
    let contract = task_engine_api_ir();

    assert_eq!(contract.gear, "task-engine");
    assert_eq!(contract.version, "v1");
    assert_eq!(
        task_engine_api_rest_http_binding().base_path,
        "/task-engine/v1"
    );
}
