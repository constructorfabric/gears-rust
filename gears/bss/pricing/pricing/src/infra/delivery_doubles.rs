//! The tenant resolver a test hands the event producer (D-576). Compiled for this crate's tests and
//! with `test-support`.
#![cfg_attr(coverage_nightly, coverage(off))]
use tenant_resolver_sdk::testing::MockTenantResolver;
use tenant_resolver_sdk::{TenantId, TenantInfo, TenantStatus};
use uuid::Uuid;

/// The platform root tenant of the producer's tests; a test's tenant is a child of it.
pub const ROOT_TENANT: Uuid = Uuid::from_u128(0x0a);

/// A tenant resolver that names [`ROOT_TENANT`]; the producer asks nothing else of it.
#[must_use]
pub fn root_tenant_resolver() -> MockTenantResolver {
    MockTenantResolver::with_tenants([TenantInfo::new(
        TenantId(ROOT_TENANT),
        "root",
        TenantStatus::Active,
    )])
}
