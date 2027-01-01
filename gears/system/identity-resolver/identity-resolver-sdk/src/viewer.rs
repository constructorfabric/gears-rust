//! The viewer of a call: the user or service that looks at the records.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

/// Checks that the context names somebody. The resolver and the REST clients call
/// it: what a viewer may see cannot be said of nobody.
///
/// # Errors
///
/// `Unauthenticated` for an anonymous context.
pub fn require_viewer(ctx: &SecurityContext) -> Result<(), CanonicalError> {
    if ctx.is_anonymous() {
        let no_viewer =
            CanonicalError::unauthenticated().with_reason("IDENTITY_RESOLVER_NO_VIEWER");
        return Err(no_viewer.create());
    }
    Ok(())
}
