//! Errors as the database driver gives them, without a database.

use std::borrow::Cow;
use std::error::Error;
use std::fmt;

use sea_orm::sqlx::error::{DatabaseError, ErrorKind};
use sea_orm::{DbErr, RuntimeErr, SqlxError};

/// What the server has answered to a statement.
#[derive(Debug)]
struct Refusal {
    code: &'static str,
    message: &'static str,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl Error for Refusal {}

impl DatabaseError for Refusal {
    fn message(&self) -> &str {
        self.message
    }

    fn code(&self) -> Option<Cow<'_, str>> {
        Some(self.code.into())
    }

    fn as_error(&self) -> &(dyn Error + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn Error + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn Error + Send + Sync + 'static> {
        self
    }

    fn constraint(&self) -> Option<&str> {
        None
    }

    fn kind(&self) -> ErrorKind {
        ErrorKind::Other
    }
}

/// A statement or a COMMIT to which the server has answered with this SQLSTATE,
/// or with this code of `SQLite`.
pub fn refused(code: &'static str, message: &'static str) -> DbErr {
    failed(SqlxError::Database(Box::new(Refusal { code, message })))
}

/// A statement or a COMMIT that has ended with this error of the driver.
pub fn failed(err: SqlxError) -> DbErr {
    DbErr::Query(RuntimeErr::SqlxError(err.into()))
}

/// The connection broke before the server had answered.
pub fn connection_lost() -> DbErr {
    let reset = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset by db.internal");
    failed(SqlxError::Io(reset))
}
