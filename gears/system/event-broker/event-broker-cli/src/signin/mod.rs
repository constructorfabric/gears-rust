//! Obtaining the credential the CLI sends. This module imports no command-line,
//! context or output type, so it can move into a shared library unchanged.

mod credential;

pub use credential::{Credential, SignInError, StaticToken, TokenSource};
