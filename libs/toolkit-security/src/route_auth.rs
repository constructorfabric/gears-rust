//! Per-route credential requirement shared by `OperationSpec`, listeners and the gateway.

/// Which credential a route requires. Exhaustive on purpose: a new policy must be
/// handled explicitly by every listener and the gateway.
///
/// A request carries one plane: on every route, a bearer and an internal token presented
/// together are refused before either is validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RouteAuth {
    /// No credential required (`.anonymous()`). A gear listener with a tenant plane still
    /// validates a presented bearer; the gateway ignores it.
    Anonymous,
    /// A validated tenant bearer is required (`.authenticated()`); an internal token is
    /// dropped unvalidated.
    Authenticated,
    /// A validated `X-ToolKit-Internal-Token` is required; a bearer is dropped unvalidated
    /// (`.platform_authenticated()`).
    Platform,
}

/// A header other than `Authorization` that a tenant-authenticated route accepts its
/// credential from. A closed list on purpose: a free header name could turn `cookie` or
/// the platform-plane token into a tenant credential.
///
/// Only the gateway reads it, and hands the value on as an ordinary bearer. A consumer
/// that ignores the declaration stays bearer-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CredentialHeader {
    /// `x-api-key`.
    XApiKey,
}

impl CredentialHeader {
    /// The header's name, in lower case.
    #[must_use]
    pub const fn header_name(self) -> &'static str {
        match self {
            Self::XApiKey => "x-api-key",
        }
    }

    /// The accepted header called `name`, compared case-insensitively.
    #[must_use]
    pub fn from_header_name(name: &str) -> Option<Self> {
        name.eq_ignore_ascii_case(Self::XApiKey.header_name())
            .then_some(Self::XApiKey)
    }
}
