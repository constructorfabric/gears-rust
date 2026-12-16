//! Selection of the executables under test.
//!
//! A topology runs real binaries. Each one is chosen by an environment variable
//! holding an absolute path (set by the Make targets), so a test never builds
//! or guesses a binary. Two flavours exist: [`validated_env_path`] checks that
//! the path is an absolute, existing, executable file, and [`env_path`] only
//! requires that the variable is set.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};

/// Reads `variable` as a path without validating it.
///
/// The error names `purpose`: `"<VAR> is required for <purpose>"`.
pub fn env_path(variable: &str, purpose: &str) -> Result<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .with_context(|| format!("{variable} is required for {purpose}"))
}

/// Reads `variable` as a path to an absolute, existing, executable file and
/// returns it canonicalized.
pub fn validated_env_path(variable: &str) -> Result<PathBuf> {
    let path = PathBuf::from(
        std::env::var_os(variable).with_context(|| format!("{variable} is required"))?,
    );
    ensure!(
        path.is_absolute(),
        "{variable} must select an absolute executable path"
    );
    let path = fs::canonicalize(path)
        .with_context(|| format!("{variable} must select an existing executable"))?;
    let metadata = path.metadata()?;
    ensure!(metadata.is_file(), "{variable} must select a file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        ensure!(
            metadata.permissions().mode() & 0o111 != 0,
            "{variable} must be executable"
        );
    }
    Ok(path)
}
