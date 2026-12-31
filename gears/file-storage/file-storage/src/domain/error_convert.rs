//! Infrastructure → domain error conversions.
//!
//! Kept out of `error.rs` so the widely-imported `DomainError` type stays free of
//! `toolkit_db` dependencies.

use sea_orm::DbErr;
use toolkit_db::secure::ScopeError;
use toolkit_db::{DbError, HasRetrySource, RetrySource};

use super::error::DomainError;

#[allow(unknown_lints, de1302_error_from_to_string)]
impl From<DbError> for DomainError {
    fn from(e: DbError) -> Self {
        match e {
            DbError::Sea(db) => Self::from(db),
            other => Self::database(other.to_string()),
        }
    }
}

#[allow(unknown_lints, de1302_error_from_to_string)]
impl From<ScopeError> for DomainError {
    fn from(e: ScopeError) -> Self {
        match e {
            ScopeError::Db(db) => Self::from(db),
            other => Self::database(other.to_string()),
        }
    }
}

#[allow(unknown_lints, de1302_error_from_to_string)]
impl From<DbErr> for DomainError {
    fn from(e: DbErr) -> Self {
        Self::database_with_source(e.to_string(), e)
    }
}

impl HasRetrySource for DomainError {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        match self {
            Self::Database {
                source: Some(source),
                ..
            } => source.downcast_ref::<DbErr>().map(Into::into),
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "error_convert_tests.rs"]
mod error_convert_tests;
