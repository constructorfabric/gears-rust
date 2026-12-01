//! The prebuilt binaries behind [`super`].

use std::path::{Path, PathBuf};

/// The variable naming the directory that holds every binary the tests run.
const BIN_DIR_VARIABLE: &str = "EBXR_BIN_DIR";

/// The directory, named by `EBXR_BIN_DIR`, that holds the prebuilt binaries
/// the tests run. `make test-event-broker-expense-reports` builds them and
/// sets the variable.
#[derive(Debug, Clone)]
pub struct Binaries {
    dir: PathBuf,
}

impl Binaries {
    /// The directory `EBXR_BIN_DIR` names.
    ///
    /// # Panics
    ///
    /// Panics naming the variable if it is unset or not an absolute path; the
    /// unset message names `make test-event-broker-expense-reports`, which
    /// builds the binaries and sets the variable. Every test calls it first,
    /// so a missing variable fails every test instead of skipping it.
    pub fn from_env() -> Self {
        let Some(dir) = std::env::var_os(BIN_DIR_VARIABLE) else {
            panic!(
                "{BIN_DIR_VARIABLE} is unset: it must name the absolute directory holding \
                 flight-control, cf-gears-event-broker-server, \
                 event-broker-expense-reports-policy and event-broker-expense-reports-service; \
                 `make test-event-broker-expense-reports` builds them and sets it"
            );
        };
        let dir = PathBuf::from(dir);
        assert!(
            dir.is_absolute(),
            "{BIN_DIR_VARIABLE} must be an absolute directory, got {}",
            dir.display()
        );
        Self { dir }
    }

    /// The stock `flight-control`, built with the `oidc-authn` feature.
    ///
    /// # Panics
    ///
    /// As [`Self::executable`].
    pub fn flight_control(&self) -> PathBuf {
        Self::executable(&self.dir, "flight-control")
    }

    /// The stock `cf-gears-event-broker-server`, built with the `oidc-authn`
    /// feature.
    ///
    /// # Panics
    ///
    /// As [`Self::executable`].
    pub fn broker(&self) -> PathBuf {
        Self::executable(&self.dir, "cf-gears-event-broker-server")
    }

    /// The example's `event-broker-expense-reports-policy`.
    ///
    /// # Panics
    ///
    /// As [`Self::executable`].
    pub fn policy(&self) -> PathBuf {
        Self::executable(&self.dir, "event-broker-expense-reports-policy")
    }

    /// The example's `event-broker-expense-reports-service`.
    ///
    /// # Panics
    ///
    /// As [`Self::executable`].
    pub fn service(&self) -> PathBuf {
        Self::executable(&self.dir, "event-broker-expense-reports-service")
    }

    /// `dir/name`, checked to be an executable file.
    ///
    /// # Panics
    ///
    /// Panics naming the full path if it is missing, not a file or not
    /// executable.
    fn executable(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let Ok(metadata) = path.metadata() else {
            panic!(
                "{BIN_DIR_VARIABLE} holds no {name}: {} does not exist",
                path.display()
            );
        };
        assert!(
            metadata.is_file(),
            "{BIN_DIR_VARIABLE}: {} is not a file",
            path.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert!(
                metadata.permissions().mode() & 0o111 != 0,
                "{BIN_DIR_VARIABLE}: {} is not executable",
                path.display()
            );
        }
        path
    }
}
