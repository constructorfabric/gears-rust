use toolkit_canonical_errors::{CanonicalError, resource_error};

use crate::domain::error::DomainError;

#[resource_error(gts_id!("cf.core.gitlab_mirror.connection.v1~"))]
struct ConnectionError;

impl From<DomainError> for CanonicalError {
    fn from(error: DomainError) -> Self {
        let detail = error.to_string();
        match error {
            DomainError::ConnectionNotFound { name } => ConnectionError::not_found(detail)
                .with_resource(name)
                .create(),
        }
    }
}
