//! The typed read of a stored derived usage declaration (P-D-287): what a consumer that evaluates
//! a derived meter, such as Rating, reads from Products in-process, through the `ClientHub`.
//!
//! The declaration and its evaluator are [`crate::derived`]; this module only carries the read, so
//! that module stays a pure description of the declaration.
use crate::derived::{DerivedUsageDeclaration, MeterId};
use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// One stored version of a derived usage type, as Products holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedDeclarationVersion {
    /// The meter asked for, always: the read is by exact code and version and never answers
    /// another version.
    pub meter: MeterId,
    /// The stored declaration.
    pub declaration: DerivedUsageDeclaration,
    /// The digest Products stored when the version was written: SHA-256 of
    /// [`crate::derived::canonical_bytes`] of the declaration. It is read, never recomputed.
    pub digest: [u8; 32],
}

/// The `ClientHub`'s read of a stored derived usage declaration, registered by Products as
/// `dyn DerivedUsageTypeReadV1`.
///
/// **Who may read (P-D-287).** A caller of `tenant` is judged on `sku:read` there, as every read
/// of a derived usage type is (O-3). A platform service subject
/// (`gts.cf.core.security.subject_service.v1~`, or its pre-rename spelling
/// `gts.cf.core.security.subject_service_principal.v1~`) whose tenant is not `tenant` is judged
/// once, on `sku:service_read` with `tenant` as the decision's context tenant, as Products' other
/// service reads are (P-D-283); the scope the decision answers must hold `tenant`. Any other caller
/// of another tenant, and a nil subject, subject tenant or `tenant`, is refused before the policy
/// is asked. The subject type only selects the question; it grants nothing by itself.
#[async_trait]
pub trait DerivedUsageTypeReadV1: Send + Sync {
    /// The version of `tenant`'s derived usage type that `meter` names: its code and its version,
    /// exactly. `Ok(None)` when `tenant` holds no type with that code, or the type no such
    /// version.
    ///
    /// # Errors
    ///
    /// 403 when the caller is refused, 503 when the policy or the store cannot answer, and 500
    /// for a stored version that does not read.
    async fn declaration(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        meter: &MeterId,
    ) -> Result<Option<DerivedDeclarationVersion>, CanonicalError>;
}
