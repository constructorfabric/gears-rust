#![allow(clippy::expect_used)]

use toolkit::contract_support::ir::contract::Idempotency;
use toolkit::contract_support::ir::validate_contract;

use super::platform_user_group_read_api_ir;

/// A binding may repeat a safe read, and it takes the gear to call from here.
#[test]
fn the_contract_belongs_to_am_and_has_only_safe_reads() {
    let contract = platform_user_group_read_api_ir();

    validate_contract(&contract).expect("a valid contract");
    assert_eq!(contract.gear, "account-management");
    assert_eq!(contract.version, "v1");
    let methods = contract.methods.iter();
    let methods: Vec<_> = methods.map(|m| (m.name.as_str(), m.idempotency)).collect();
    let safe = Idempotency::SafeRead;
    assert_eq!(
        methods,
        [
            ("get_direct_group_ids", safe),
            ("validate_group_principal", safe)
        ]
    );
}
