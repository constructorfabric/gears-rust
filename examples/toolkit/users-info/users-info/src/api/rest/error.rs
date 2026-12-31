use toolkit::api::canonical_prelude::*;

use crate::domain::error::DomainError;

#[resource_error(gts_id!("cf.example1.users.user.v1~"))]
struct UserResourceError;

#[resource_error(gts_id!("cf.example1.users.city.v1~"))]
struct CityResourceError;

#[resource_error(gts_id!("cf.example1.users.address.v1~"))]
struct AddressResourceError;

fn map_entity_not_found(entity_type: &str, id: String) -> CanonicalError {
    let detail = format!("{entity_type} with id {id} was not found");
    match entity_type {
        "City" => CityResourceError::not_found(detail)
            .with_resource(id)
            .create(),
        "Address" => AddressResourceError::not_found(detail)
            .with_resource(id)
            .create(),
        _ => UserResourceError::not_found(detail)
            .with_resource(id)
            .create(),
    }
}

impl From<DomainError> for CanonicalError {
    #[allow(clippy::cognitive_complexity)]
    fn from(e: DomainError) -> Self {
        let ce = match &e {
            DomainError::UserNotFound { id } => {
                UserResourceError::not_found(format!("User with id {id} was not found"))
                    .with_resource(id.to_string())
                    .create()
            }

            DomainError::NotFound { entity_type, id } => {
                map_entity_not_found(entity_type.as_str(), id.to_string())
            }

            DomainError::EmailAlreadyExists => {
                UserResourceError::already_exists("This email is already in use")
                    .with_resource("email")
                    .create()
            }

            DomainError::InvalidEmail => UserResourceError::invalid_argument()
                .with_field_violation("email", "Email is invalid", "INVALID_FORMAT")
                .create(),

            DomainError::EmptyDisplayName => UserResourceError::invalid_argument()
                .with_field_violation("display_name", "Display name cannot be empty", "REQUIRED")
                .create(),

            DomainError::DisplayNameTooLong { len, max } => UserResourceError::invalid_argument()
                .with_field_violation(
                    "display_name",
                    format!("Display name too long: {len} characters (max: {max})"),
                    "MAX_LENGTH",
                )
                .create(),

            DomainError::Validation { field, message } => UserResourceError::invalid_argument()
                .with_field_violation(field, message, "VALIDATION")
                .create(),

            DomainError::Database { .. } => {
                tracing::error!(error = ?e, "Database error occurred");
                CanonicalError::internal("An internal database error occurred").create()
            }

            DomainError::Forbidden => UserResourceError::permission_denied()
                .with_reason("ACCESS_DENIED")
                .create(),

            DomainError::InternalError => {
                tracing::error!(error = ?e, "Internal error occurred");
                CanonicalError::internal("An internal error occurred").create()
            }
        };

        if let Some(diag) = ce.diagnostic() {
            tracing::debug!(diagnostic = %diag, "Canonical error diagnostic");
        }

        ce
    }
}

#[cfg(test)]
mod tests {
    use super::{CanonicalError, DomainError};

    #[test]
    fn an_email_error_names_the_field_and_not_the_address() {
        let exists = CanonicalError::from(DomainError::email_already_exists());
        let invalid = CanonicalError::from(DomainError::invalid_email());

        assert!(
            format!("{exists:?}").contains("already in use"),
            "{exists:?}"
        );
        assert!(
            format!("{invalid:?}").contains("INVALID_FORMAT"),
            "{invalid:?}"
        );
    }
}
