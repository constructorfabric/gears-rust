use thiserror::Error;
use toolkit_macros::domain_model;

#[domain_model]
#[derive(Debug, Error)]
pub enum DomainError {
    #[error("Connection '{name}' was not found")]
    ConnectionNotFound { name: String },
}
