//! Where the settings of a run come from.

mod file;
mod resolve;

pub use file::{
    ContextEntry, ContextFile, ContextFileError, ContextIdentity, ContextUpdate, FileLocation,
};
pub use resolve::{
    ConfigSource, ContextResolver, ContextSelection, CredentialOrigin, Environment, Flags,
    IdentityOrigin, OutputOrigin, ResolveError, ResolvedContext, ResolvedToken, ResolvedWhoami,
    SettingOrigin, StdoutKind,
};
pub(crate) use resolve::{ReadCappedError, read_capped};
