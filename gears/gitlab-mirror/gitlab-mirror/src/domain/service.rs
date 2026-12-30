use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use tracing::debug;

use crate::domain::connection::Connection;
use crate::domain::error::DomainError;

#[domain_model]
pub struct Service;

impl Service {
    #[allow(
        clippy::unused_self,
        reason = "the service gets its storage with issue 6759"
    )]
    pub fn get_connection(
        &self,
        ctx: &SecurityContext,
        name: &str,
    ) -> Result<Connection, DomainError> {
        debug!(tenant_id = %ctx.subject_tenant_id(), connection = name, "Connection not found");
        Err(DomainError::ConnectionNotFound {
            name: name.to_owned(),
        })
    }
}
