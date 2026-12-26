use toolkit_contract::ir::binding::{HttpFieldBinding, HttpMethod};
use toolkit_contract::ir::contract::Idempotency;
use toolkit_contract::ir::{validate_contract, validate_http_binding};

use super::*;
use crate::identity_directory_api_rest_http_binding;

#[test]
fn both_contracts_belong_to_the_resolver_and_have_the_same_safe_reads() {
    for contract in [
        identity_directory_api_ir(),
        identity_directory_plugin_backend_ir(),
    ] {
        validate_contract(&contract).expect("a valid contract");
        assert_eq!(contract.gear, "identity-resolver");
        assert_eq!(contract.version, "v1");
        let methods = contract.methods.iter();
        let methods: Vec<_> = methods.map(|m| (m.name.as_str(), m.idempotency)).collect();
        assert_eq!(
            methods,
            [
                ("get_users", Idempotency::SafeRead),
                ("get_groups", Idempotency::SafeRead),
                ("is_user_in_tenant", Idempotency::SafeRead),
            ]
        );
    }
}

/// No route has a parameter that could take an id into a URL.
#[test]
fn every_method_has_a_post_binding_without_parameters() {
    let binding = identity_directory_api_rest_http_binding();
    validate_http_binding(&identity_directory_api_ir(), &binding).expect("a complete binding");

    assert_eq!(binding.base_path, "/identity-resolver/v1/directory");
    let routes = binding.methods.iter();
    let routes: Vec<_> = routes
        .map(|m| (m.method_name.as_str(), m.path_template.as_str()))
        .collect();
    assert_eq!(
        routes,
        [
            ("get_users", "/users/lookup"),
            ("get_groups", "/groups/lookup"),
            ("is_user_in_tenant", "/user-in-tenant/lookup"),
        ]
    );
    for method in &binding.methods {
        assert_eq!(method.http_method, HttpMethod::Post);
        assert!(matches!(
            method.field_bindings[..],
            [HttpFieldBinding::Body]
        ));
        assert!(!method.retryable, "one attempt per call");
    }
}
