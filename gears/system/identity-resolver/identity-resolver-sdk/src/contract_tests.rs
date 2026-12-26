use toolkit_contract::ir::contract::Idempotency;
use toolkit_contract::ir::{validate_contract, validate_http_binding};

use super::*;
use crate::identity_resolver_api_rest_http_binding;

/// A binding may repeat a safe read, and it takes the gear to call from here.
#[test]
fn both_contracts_belong_to_the_resolver_and_have_the_same_safe_reads() {
    for contract in [
        identity_resolver_api_ir(),
        identity_resolver_plugin_backend_ir(),
    ] {
        validate_contract(&contract).expect("a valid contract");
        assert_eq!(contract.gear, "identity-resolver");
        assert_eq!(contract.version, "v1");
        let methods = contract.methods.iter();
        let methods: Vec<_> = methods.map(|m| (m.name.as_str(), m.idempotency)).collect();
        assert_eq!(
            methods,
            [
                ("get_direct_group_ids", Idempotency::SafeRead),
                ("get_group_state", Idempotency::SafeRead),
            ]
        );
    }
}

/// Both ids of a request are in the body: neither route has a parameter that
/// could take one into a URL.
#[test]
fn every_method_has_a_post_binding_without_parameters() {
    let binding = identity_resolver_api_rest_http_binding();
    validate_http_binding(&identity_resolver_api_ir(), &binding).expect("a complete binding");

    assert_eq!(binding.base_path, "/identity-resolver/v1");
    let routes: Vec<_> = binding
        .methods
        .iter()
        .map(|m| (m.method_name.as_str(), m.path_template.as_str()))
        .collect();
    assert_eq!(
        routes,
        [
            ("get_direct_group_ids", "/direct-groups/lookup"),
            ("get_group_state", "/group-state/lookup"),
        ]
    );
    for method in &binding.methods {
        use toolkit_contract::ir::binding::{HttpFieldBinding, HttpMethod};
        assert_eq!(method.http_method, HttpMethod::Post);
        assert!(matches!(
            method.field_bindings[..],
            [HttpFieldBinding::Body]
        ));
        assert!(!method.retryable, "one attempt per call");
    }
}
