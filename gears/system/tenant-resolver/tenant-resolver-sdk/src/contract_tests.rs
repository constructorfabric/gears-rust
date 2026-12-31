use toolkit_contract::ir::contract::Idempotency;

use super::*;

const METHODS: [&str; 6] = [
    "get_tenant",
    "get_root_tenant",
    "get_tenants",
    "get_ancestors",
    "get_descendants",
    "is_ancestor",
];

fn assert_safe_reads(ir: &toolkit_contract::ir::contract::ContractIr) {
    assert_eq!(ir.gear, "tenant-resolver");
    assert_eq!(ir.version, "v1");
    let mut names: Vec<&str> = ir.methods.iter().map(|m| m.name.as_str()).collect();
    names.sort_unstable();
    let mut expected = METHODS;
    expected.sort_unstable();
    assert_eq!(names, expected);
    for method in &ir.methods {
        assert_eq!(method.idempotency, Idempotency::SafeRead, "{}", method.name);
    }
}

#[test]
fn the_api_ir_has_six_safe_reads() {
    assert_safe_reads(&platform_tenant_resolver_api_ir());
}

#[test]
fn the_backend_ir_mirrors_the_api() {
    assert_safe_reads(&tenant_resolver_plugin_backend_ir());
}
