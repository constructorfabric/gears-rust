//! The credential the CLI sends, and where a static one is read from.

use std::fmt;
use std::io;
use std::path::PathBuf;

use secrecy::SecretString;

/// Where a static bearer token is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenSource {
    /// An environment variable, by name.
    Env(String),
    /// A file holding the token.
    File(PathBuf),
}

/// The place the token is read from: the variable's name, or
/// `token file <path>`.
impl fmt::Display for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env(name) => f.write_str(name),
            Self::File(path) => write!(f, "token file {}", path.display()),
        }
    }
}

/// One static bearer token, read from its source on each run and never
/// cached.
#[derive(Debug, Clone)]
pub struct StaticToken(SecretString);

impl StaticToken {
    /// Reads the token from `source`; `lookup` answers the source's raw
    /// value: a variable's value, or a file's contents. A file's contents
    /// lose exactly one trailing `\n` or `\r\n`; nothing else is trimmed.
    ///
    /// # Errors
    ///
    /// [`SignInError::NoCredential`] when the source holds no value or an
    /// empty one, and whatever `lookup` fails with: for a file,
    /// [`SignInError::Unreadable`] or [`SignInError::Oversize`].
    pub fn read(
        source: &TokenSource,
        lookup: impl Fn(&TokenSource) -> Result<Option<String>, SignInError>,
    ) -> Result<Self, SignInError> {
        let value = lookup(source)?;
        let token = match (source, value) {
            (TokenSource::File(_), Some(contents)) => Some(Self::without_one_newline(contents)),
            (_, value) => value,
        };
        match token {
            Some(token) if !token.is_empty() => Ok(Self(SecretString::from(token))),
            _ => Err(SignInError::NoCredential {
                origin: source.clone(),
            }),
        }
    }

    fn without_one_newline(mut contents: String) -> String {
        let kept = contents
            .strip_suffix("\r\n")
            .or_else(|| contents.strip_suffix('\n'))
            .map_or(contents.len(), str::len);
        contents.truncate(kept);
        contents
    }
}

/// Yields the access token the CLI sends.
#[derive(Debug, Clone)]
pub enum Credential {
    /// A bearer token the caller supplies as is.
    StaticBearer(StaticToken),
}

impl Credential {
    /// The bearer token to send with each request.
    #[must_use]
    pub fn bearer(&self) -> SecretString {
        match self {
            Self::StaticBearer(token) => token.0.clone(),
        }
    }
}

/// Why no credential could be obtained. No variant quotes a token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignInError {
    #[error("no credential: {origin} is empty or not set")]
    NoCredential { origin: TokenSource },
    #[error("no credential: cannot read {origin}: {kind}")]
    Unreadable {
        origin: TokenSource,
        kind: io::ErrorKind,
    },
    #[error("no credential: {origin} is larger than the 1 MiB cap")]
    Oversize { origin: TokenSource },
}
