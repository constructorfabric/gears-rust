//! TLS bundles (ADR-0013, `cpt-cf-adr-encryption-between-processes`).
//!
//! A bundle is a named set of PEM files: an identity (certificate chain and
//! private key) and a trust set (`ca`). [`TlsBundle::load`] reads and
//! validates the files; [`TlsBundle::reload_if_changed`] re-reads them and
//! swaps in the new material only when it validates. Readers take one
//! immutable [`TlsMaterial`] snapshot, so identity and trust always come from
//! the same generation of files. The files are read twice and used only when
//! both reads agree. That catches a set replaced while it is being read (the
//! atomic swap of a Kubernetes volume), not files written one after another
//! with a pause: a set read in the pause is validated, and used if valid (the
//! new identity with the old `ca`), until the next poll reads the rest.
//!
//! The initial load (`TLS bundle loaded`) and each successful reload
//! (`TLS bundle reloaded`) are logged at `INFO` with the bundle name, the
//! generation and the SHA-256 fingerprints of the leaf and of the sorted
//! trusted CA certificates ([`TlsMaterial::fingerprints`]), taken from the
//! snapshot published. Private keys and PEM text are never logged.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::RootCertStore;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::{CertifiedKey, SigningKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::x509;

/// Default `reload_interval` of a bundle.
pub const DEFAULT_RELOAD_INTERVAL: Duration = Duration::from_secs(30);

/// Lowest TLS version a bundle negotiates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMinVersion {
    /// TLS 1.2 and 1.3 (default).
    #[default]
    Tls12,
    /// TLS 1.3 only.
    Tls13,
}

/// How traffic between Gears processes is protected
/// (`tls.between_processes`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BetweenProcesses {
    /// Nothing declared (default): listeners and clients use TLS where they
    /// are configured to.
    #[default]
    None,
    /// `ToolKit` encrypts every inter-process hop with its own TLS.
    Native,
    /// A declared service mesh encrypts every inter-process hop; `ToolKit`
    /// speaks plaintext to its local proxy.
    Mesh,
}

impl fmt::Display for BetweenProcesses {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Native => "native",
            Self::Mesh => "mesh",
        })
    }
}

/// The files and settings of one bundle (`tls.bundles.<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TlsBundleSpec {
    /// PEM certificate chain, leaf first.
    pub certificate: Option<PathBuf>,
    /// PEM private key of the leaf: PKCS#8, PKCS#1 (RSA) or SEC1 (EC).
    pub private_key: Option<PathBuf>,
    /// PEM trust bundle: the complete trust set for peers.
    pub ca: Option<PathBuf>,
    /// Lowest negotiated TLS version.
    pub min_version: TlsMinVersion,
    /// How often the files are re-read; zero turns reloading off.
    pub reload_interval: Duration,
}

impl TlsBundleSpec {
    /// A spec with the given files, TLS 1.2 and the default reload interval.
    #[must_use]
    pub fn new(
        certificate: Option<PathBuf>,
        private_key: Option<PathBuf>,
        ca: Option<PathBuf>,
    ) -> Self {
        Self {
            certificate,
            private_key,
            ca,
            min_version: TlsMinVersion::default(),
            reload_interval: DEFAULT_RELOAD_INTERVAL,
        }
    }

    /// Set the lowest negotiated TLS version.
    #[must_use]
    pub fn with_min_version(mut self, min_version: TlsMinVersion) -> Self {
        self.min_version = min_version;
        self
    }

    /// Set the reload interval; zero turns reloading off.
    #[must_use]
    pub fn with_reload_interval(mut self, reload_interval: Duration) -> Self {
        self.reload_interval = reload_interval;
        self
    }
}

/// Why a bundle could not be loaded. Messages name the bundle, the setting
/// and the file, never key material.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TlsBundleError {
    /// A `fips` build has no installed crypto provider to load the bundle with.
    #[error("tls.bundles.{bundle}: {source}")]
    NoCryptoProvider {
        /// Bundle name.
        bundle: String,
        /// How to install one.
        #[source]
        source: super::NoCryptoProvider,
    },
    /// The bundle's settings are inconsistent.
    #[error("tls.bundles.{bundle}: {reason}")]
    Config {
        /// Bundle name.
        bundle: String,
        /// What is wrong.
        reason: String,
    },
    /// A file could not be read.
    #[error("tls.bundles.{bundle}.{setting}: cannot read {}: {source}", path.display())]
    Read {
        /// Bundle name.
        bundle: String,
        /// `certificate`, `private_key` or `ca`.
        setting: &'static str,
        /// The file.
        path: PathBuf,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The files kept changing while they were read, so no consistent set
    /// could be loaded.
    #[error(
        "tls.bundles.{bundle}: the files kept changing while they were being read; \
         no consistent set could be loaded"
    )]
    Unstable {
        /// Bundle name.
        bundle: String,
    },
    /// A file was read but its content is refused.
    #[error("tls.bundles.{bundle}.{setting}: {reason} ({})", path.display())]
    Invalid {
        /// Bundle name.
        bundle: String,
        /// `certificate`, `private_key` or `ca`.
        setting: &'static str,
        /// The file.
        path: PathBuf,
        /// What is wrong.
        reason: String,
    },
}

/// One validated generation of a bundle's files.
///
/// Immutable: a reload produces a new snapshot, so whoever holds one sees a
/// consistent identity and trust set.
#[derive(Clone)]
pub struct TlsMaterial {
    generation: u64,
    identity: Option<Arc<CertifiedKey>>,
    trust: Option<Arc<RootCertStore>>,
    trust_certificates: Arc<[CertificateDer<'static>]>,
    leaf_not_after: Option<SystemTime>,
}

impl TlsMaterial {
    /// Starts at 1 and grows by one with every successful reload.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The certificate chain and the key loaded through the provider, when
    /// the bundle has `certificate` and `private_key`.
    #[must_use]
    pub fn identity(&self) -> Option<&Arc<CertifiedKey>> {
        self.identity.as_ref()
    }

    /// The trust set from `ca`, when the bundle has one.
    #[must_use]
    pub fn trust(&self) -> Option<&Arc<RootCertStore>> {
        self.trust.as_ref()
    }

    /// The certificates of `ca` (empty without `ca`).
    #[must_use]
    pub fn trust_certificates(&self) -> &[CertificateDer<'static>] {
        &self.trust_certificates
    }

    /// When the leaf certificate expires.
    #[must_use]
    pub fn leaf_not_after(&self) -> Option<SystemTime> {
        self.leaf_not_after
    }

    /// SHA-256 fingerprints of this generation's public certificates, through
    /// the application crypto facade ([`crate::crypto::hash::Sha256`]). Only
    /// DER certificates are hashed: never the private key or PEM text.
    ///
    /// # Errors
    /// The application crypto backend is unavailable.
    pub fn fingerprints(&self) -> Result<TlsFingerprints, crate::crypto::CryptoError> {
        crate::crypto::initialize()?;
        let leaf = self
            .identity
            .as_ref()
            .and_then(|key| key.cert.first())
            .map(sha256_fingerprint);
        let mut trust: Vec<String> = self
            .trust_certificates
            .iter()
            .map(sha256_fingerprint)
            .collect();
        trust.sort_unstable();
        trust.dedup();
        Ok(TlsFingerprints { leaf, trust })
    }
}

/// SHA-256 fingerprints of one bundle generation (ADR-0013 "Rotation"):
/// lowercase hex over each certificate's DER encoding, as
/// `openssl x509 -outform DER | sha256sum` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TlsFingerprints {
    /// The leaf certificate, when the bundle has an identity.
    pub leaf: Option<String>,
    /// The `ca` certificates, sorted, without duplicates; empty without `ca`.
    pub trust: Vec<String>,
}

fn sha256_fingerprint(der: &CertificateDer<'_>) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digest = crate::crypto::hash::Sha256::digest(der);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// Log the material `bundle` publishes, at `INFO`: its generation and
/// fingerprints come from `material` itself, the exact snapshot published.
fn log_published(bundle: &str, material: &TlsMaterial, message: &'static str) {
    let generation = material.generation();
    match material.fingerprints() {
        Ok(fingerprints) => {
            let leaf_sha256 = fingerprints.leaf.as_deref().unwrap_or("none");
            let trust_ca_sha256 = fingerprints.trust.join(",");
            tracing::info!(
                bundle,
                generation,
                leaf_sha256,
                trust_ca_sha256 = %trust_ca_sha256,
                "{message}"
            );
        }
        Err(error) => tracing::warn!(
            bundle,
            generation,
            %error,
            "{message}; certificate fingerprints are unavailable"
        ),
    }
}

const LOADED: &str = "TLS bundle loaded";
const RELOADED: &str = "TLS bundle reloaded";

impl fmt::Debug for TlsMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsMaterial")
            .field("generation", &self.generation)
            .field("identity", &self.identity.is_some())
            .field("trust", &self.trust.as_ref().map(|t| t.len()))
            .field("trust_certificates", &self.trust_certificates.len())
            .field("leaf_not_after", &self.leaf_not_after)
            .finish()
    }
}

/// What [`TlsBundle::reload_if_changed`] did.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReloadOutcome {
    /// No file changed (or they still hold content that already failed).
    Unchanged,
    /// New material is in use from this generation on.
    Reloaded {
        /// Generation of the new material.
        generation: u64,
    },
    /// The files changed while they were being read, so what was read may mix
    /// two rotations. The previous material stays and the next poll reads
    /// again; this is not a failed reload, but every fifth in a row is logged
    /// as a warning.
    ChangedDuringRead,
    /// The files changed but do not validate; the previous material stays.
    Failed(TlsBundleError),
}

/// Change detection of the reloader: the content of the files, compared
/// byte for byte (three small files; no hash, so loading does not depend on
/// the application crypto backend).
struct ReloadState {
    /// Content of the files in use.
    current: Files,
    /// The last failure: the content that failed (`None` when a file could
    /// not be read) and the error message. Only for logging and counting a
    /// failure once; content that differs from `current` is validated again
    /// on every poll, so a failure that depends on time (a leaf that is not
    /// valid yet) clears by itself.
    last_failure: Option<(Option<Files>, String)>,
    /// How many polls in a row ended in [`ReloadOutcome::ChangedDuringRead`].
    unsettled: u32,
}

/// Every how many [`ReloadOutcome::ChangedDuringRead`] in a row a warning is
/// logged: files that never settle keep an old leaf in use until it expires.
const UNSETTLED_WARN_EVERY: u32 = 5;

/// A loaded, reloadable bundle. Share it as `Arc<TlsBundle>`.
pub struct TlsBundle {
    name: String,
    spec: TlsBundleSpec,
    provider: Arc<CryptoProvider>,
    material: RwLock<Arc<TlsMaterial>>,
    reload: Mutex<ReloadState>,
    reload_failures: AtomicU64,
    client_fips_logged: AtomicBool,
}

impl fmt::Debug for TlsBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsBundle")
            .field("name", &self.name)
            .field("spec", &self.spec)
            .field("material", &self.current())
            .finish_non_exhaustive()
    }
}

impl TlsBundle {
    /// Load and validate `spec` with the process TLS provider
    /// ([`super::tls_provider`]): the installed one. Only a build without
    /// `fips` falls back to the platform provider when none is installed.
    ///
    /// # Errors
    /// [`TlsBundleError::NoCryptoProvider`] in a `fips` build with no installed
    /// provider; otherwise see [`Self::load_with`].
    pub fn load(name: &str, spec: TlsBundleSpec) -> Result<Arc<Self>, TlsBundleError> {
        let provider =
            super::tls_provider().map_err(|source| TlsBundleError::NoCryptoProvider {
                bundle: name.to_owned(),
                source,
            })?;
        Self::load_with(name, spec, provider, SystemTime::now())
    }

    /// Load and validate `spec`, checking the key against `provider` and the
    /// leaf validity against `now`.
    ///
    /// For tests and other callers that control the provider themselves: it
    /// does not require `provider` to be the installed one, in a `fips` build
    /// either. Everything else calls [`Self::load`].
    ///
    /// # Errors
    /// [`TlsBundleError::Config`] when `certificate` and `private_key` are not
    /// set together or the bundle has neither an identity nor `ca`;
    /// [`TlsBundleError::Read`] for an unreadable file;
    /// [`TlsBundleError::Unstable`] when the files do not stop changing while
    /// they are read;
    /// [`TlsBundleError::Invalid`] when a file does not parse, the chain is
    /// out of order, the leaf is outside its validity window, the provider
    /// refuses the key, or the key does not match the leaf.
    pub fn load_with(
        name: &str,
        spec: TlsBundleSpec,
        provider: Arc<CryptoProvider>,
        now: SystemTime,
    ) -> Result<Arc<Self>, TlsBundleError> {
        check_spec(name, &spec)?;
        let files = read_settled(name, || read_files(name, &spec))?;
        let material = Arc::new(validate(name, &spec, &files, &provider, now, 1)?);
        log_published(name, &material, LOADED);
        Ok(Arc::new(Self {
            name: name.to_owned(),
            spec,
            provider,
            material: RwLock::new(material),
            reload: Mutex::new(ReloadState {
                current: files,
                last_failure: None,
                unsettled: 0,
            }),
            reload_failures: AtomicU64::new(0),
            client_fips_logged: AtomicBool::new(false),
        }))
    }

    /// The bundle's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The bundle's files and settings.
    #[must_use]
    pub fn spec(&self) -> &TlsBundleSpec {
        &self.spec
    }

    /// The provider the material was validated with.
    #[must_use]
    pub fn provider(&self) -> &Arc<CryptoProvider> {
        &self.provider
    }

    /// Whether the bundle has a trust set (`ca`).
    #[must_use]
    pub fn has_ca(&self) -> bool {
        self.spec.ca.is_some()
    }

    /// Whether the bundle has an identity (`certificate` and `private_key`).
    #[must_use]
    pub fn has_identity(&self) -> bool {
        self.spec.certificate.is_some()
    }

    /// The material in use. Cheap: one read lock and an `Arc` clone.
    #[must_use]
    pub fn current(&self) -> Arc<TlsMaterial> {
        // Writers only assign the whole `Arc`, so a poisoned lock still holds
        // a complete snapshot.
        Arc::clone(&self.material.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// How many reloads failed since the bundle was loaded, plus failures
    /// reported by consumers with [`Self::record_failure`]. A failure that
    /// repeats on every poll (the same content with the same error, or the
    /// same unreadable file) is counted, and logged at error level, once.
    #[must_use]
    pub fn reload_failures(&self) -> u64 {
        self.reload_failures.load(Ordering::Relaxed)
    }

    /// Re-read the files; when their content changed and validates, swap the
    /// new material in. A failure keeps the previous material, is logged with
    /// the bundle and file (never key bytes) and counted in
    /// [`Self::reload_failures`].
    ///
    /// New content is read twice, and used only when both reads agree: files
    /// replaced between two reads (a Kubernetes volume update) would otherwise
    /// pair the old identity with the new `ca`. See
    /// [`ReloadOutcome::ChangedDuringRead`]. A read error, of either read, is a
    /// failed reload.
    ///
    /// Blocking file I/O: call it from a blocking context. Meant for one
    /// caller at a time (the bundle's reloader).
    pub fn reload_if_changed(&self, now: SystemTime) -> ReloadOutcome {
        self.reload_with(now, || read_files(&self.name, &self.spec))
    }

    fn reload_with(
        &self,
        now: SystemTime,
        mut read: impl FnMut() -> Result<Files, TlsBundleError>,
    ) -> ReloadOutcome {
        let files = match read() {
            Ok(files) => files,
            Err(err) => return self.fail(None, err),
        };
        {
            let mut state = self.reload.lock().unwrap_or_else(PoisonError::into_inner);
            if state.current == files {
                // Back to the content in use: a later failure is news again.
                state.last_failure = None;
                state.unsettled = 0;
                return ReloadOutcome::Unchanged;
            }
        }
        match read() {
            Ok(again) if again == files => {}
            Ok(_) => return self.changed_during_read(),
            Err(err) => return self.fail(None, err),
        }
        // Content that differs from the material in use is validated on every
        // poll, also when it failed before: whether a leaf is valid depends on
        // `now`.
        let generation = self.current().generation + 1;
        match validate(
            &self.name,
            &self.spec,
            &files,
            &self.provider,
            now,
            generation,
        ) {
            Ok(material) => {
                let material = Arc::new(material);
                *self
                    .material
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = Arc::clone(&material);
                {
                    let mut state = self.reload.lock().unwrap_or_else(PoisonError::into_inner);
                    state.current = files;
                    state.last_failure = None;
                    state.unsettled = 0;
                }
                // From the snapshot just published, not `current()`: the log
                // names exactly the generation and certificates swapped in.
                log_published(&self.name, &material, RELOADED);
                ReloadOutcome::Reloaded { generation }
            }
            Err(err) => self.fail(Some(files), err),
        }
    }

    fn changed_during_read(&self) -> ReloadOutcome {
        let consecutive = {
            let mut state = self.reload.lock().unwrap_or_else(PoisonError::into_inner);
            state.unsettled = state.unsettled.saturating_add(1);
            state.unsettled
        };
        if consecutive.is_multiple_of(UNSETTLED_WARN_EVERY) {
            tracing::warn!(
                bundle = %self.name,
                consecutive,
                "TLS bundle files changed while being read on several polls in a row; keeping \
                 the previous material"
            );
        } else {
            tracing::debug!(
                bundle = %self.name,
                consecutive,
                "TLS bundle files changed while being read; reading them again on the next poll"
            );
        }
        ReloadOutcome::ChangedDuringRead
    }

    fn fail(&self, files: Option<Files>, err: TlsBundleError) -> ReloadOutcome {
        let failure = (files, err.to_string());
        let repeated = {
            let mut state = self.reload.lock().unwrap_or_else(PoisonError::into_inner);
            let repeated = state.last_failure.as_ref() == Some(&failure);
            state.last_failure = Some(failure);
            state.unsettled = 0;
            repeated
        };
        if repeated {
            tracing::debug!(
                bundle = %self.name,
                error = %err,
                "TLS bundle reload still failing; keeping the previous material"
            );
        } else {
            self.reload_failures.fetch_add(1, Ordering::Relaxed);
            tracing::error!(
                bundle = %self.name,
                error = %err,
                "TLS bundle reload failed; keeping the previous material"
            );
        }
        ReloadOutcome::Failed(err)
    }

    /// Count a failure to apply this bundle's current material that a
    /// consumer met after the reload (for example a TLS client that could
    /// not build its config from it). The consumer logs the reason.
    pub fn record_failure(&self) {
        self.reload_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Log, once per bundle, whether the first TLS client config built from it
    /// reports `fips()` (ADR-0013 "FIPS behaviour"). The code that builds
    /// client configs calls it; every config of a bundle comes from the same
    /// provider and hardening, so the first one speaks for all.
    pub fn log_client_config(&self, fips: bool) {
        if !self.client_fips_logged.swap(true, Ordering::Relaxed) {
            tracing::info!(bundle = %self.name, fips, "TLS client config built from the bundle");
        }
    }

    /// Poll the files every `reload_interval` until `shutdown` completes. A
    /// zero interval returns at once. Each poll runs on the blocking pool.
    #[cfg(feature = "tls-reload")]
    pub async fn watch<F>(self: Arc<Self>, shutdown: F)
    where
        F: std::future::Future<Output = ()>,
    {
        let interval = self.spec.reload_interval;
        if interval.is_zero() {
            return;
        }
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => return,
                () = tokio::time::sleep(interval) => {}
            }
            let bundle = Arc::clone(&self);
            let polled =
                tokio::task::spawn_blocking(move || bundle.reload_if_changed(SystemTime::now()))
                    .await;
            if let Err(err) = polled {
                self.reload_failures.fetch_add(1, Ordering::Relaxed);
                tracing::error!(bundle = %self.name, error = %err, "TLS bundle reload task failed");
            }
        }
    }
}

fn check_spec(name: &str, spec: &TlsBundleSpec) -> Result<(), TlsBundleError> {
    let config = |reason: &str| TlsBundleError::Config {
        bundle: name.to_owned(),
        reason: reason.to_owned(),
    };
    match (&spec.certificate, &spec.private_key) {
        (Some(_), None) => return Err(config("`certificate` is set without `private_key`")),
        (None, Some(_)) => return Err(config("`private_key` is set without `certificate`")),
        _ => {}
    }
    if spec.certificate.is_none() && spec.ca.is_none() {
        return Err(config(
            "defines neither `certificate`/`private_key` nor `ca`",
        ));
    }
    Ok(())
}

/// The raw content of a bundle's files.
#[derive(PartialEq, Eq)]
struct Files {
    certificate: Option<Vec<u8>>,
    private_key: Option<Zeroizing<Vec<u8>>>,
    ca: Option<Vec<u8>>,
}

/// How often [`read_settled`] reads the files at most.
const MAX_LOAD_READS: usize = 6;

/// Read until two reads in a row agree, so the result is not a set replaced
/// while it was being read. An atomic replacement (a Kubernetes volume update) costs at most
/// two extra reads.
fn read_settled(
    name: &str,
    mut read: impl FnMut() -> Result<Files, TlsBundleError>,
) -> Result<Files, TlsBundleError> {
    let mut previous = read()?;
    for _ in 1..MAX_LOAD_READS {
        let next = read()?;
        if next == previous {
            return Ok(next);
        }
        previous = next;
    }
    Err(TlsBundleError::Unstable {
        bundle: name.to_owned(),
    })
}

fn read_files(name: &str, spec: &TlsBundleSpec) -> Result<Files, TlsBundleError> {
    let read = |setting: &'static str, path: &Path| {
        std::fs::read(path).map_err(|source| TlsBundleError::Read {
            bundle: name.to_owned(),
            setting,
            path: path.to_owned(),
            source,
        })
    };
    Ok(Files {
        certificate: spec
            .certificate
            .as_deref()
            .map(|p| read("certificate", p))
            .transpose()?,
        private_key: spec
            .private_key
            .as_deref()
            .map(|p| read("private_key", p).map(Zeroizing::new))
            .transpose()?,
        ca: spec.ca.as_deref().map(|p| read("ca", p)).transpose()?,
    })
}

fn validate(
    name: &str,
    spec: &TlsBundleSpec,
    files: &Files,
    provider: &CryptoProvider,
    now: SystemTime,
    generation: u64,
) -> Result<TlsMaterial, TlsBundleError> {
    let invalid =
        |setting: &'static str, path: &Option<PathBuf>, reason: String| TlsBundleError::Invalid {
            bundle: name.to_owned(),
            setting,
            path: path.clone().unwrap_or_default(),
            reason,
        };

    let mut identity = None;
    let mut leaf_not_after = None;
    if let (Some(cert_pem), Some(key_pem)) = (&files.certificate, &files.private_key) {
        let cert_err = |reason| invalid("certificate", &spec.certificate, reason);
        let chain = parse_certificates(cert_pem).map_err(cert_err)?;
        let fields = chain
            .iter()
            .enumerate()
            .map(|(i, cert)| {
                x509::parse(cert).map_err(|e| {
                    cert_err(format!(
                        "certificate #{i} is not a valid X.509 certificate: {e}"
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        check_chain_order(&fields).map_err(cert_err)?;
        let leaf = &fields[0];
        let not_after = check_validity(leaf, now).map_err(cert_err)?;
        leaf_not_after = Some(not_after);

        let key_err = |reason: &str| invalid("private_key", &spec.private_key, reason.to_owned());
        // The parse error is produced from key bytes: never interpolate it.
        let key_der = PrivateKeyDer::from_pem_slice(key_pem)
            .map_err(|_| key_err("not a PEM private key (PKCS#8, PKCS#1 or SEC1)"))?;
        // The provider's error describes the key type, never its bytes.
        let signing_key = provider
            .key_provider
            .load_private_key(key_der)
            .map_err(|e| key_err(&format!("the TLS provider refuses this private key: {e}")))?;
        key_matches(&chain, &signing_key, leaf, provider).map_err(|reason| key_err(&reason))?;
        identity = Some(Arc::new(CertifiedKey::new(chain, signing_key)));
    }

    let (trust, trust_certificates): (_, Arc<[CertificateDer<'static>]>) =
        if let Some(ca_pem) = &files.ca {
            let ca_err = |reason| invalid("ca", &spec.ca, reason);
            let certs = parse_certificates(ca_pem).map_err(ca_err)?;
            let mut store = RootCertStore::empty();
            for (i, cert) in certs.iter().enumerate() {
                store.add(cert.clone()).map_err(|e| {
                    ca_err(format!(
                        "certificate #{i} is not a usable trust anchor: {e}"
                    ))
                })?;
            }
            (Some(Arc::new(store)), certs.into())
        } else {
            (None, Arc::from(Vec::new()))
        };

    let material = TlsMaterial {
        generation,
        identity,
        trust,
        trust_certificates,
        leaf_not_after,
    };
    check_client_config(&material, spec.min_version, provider).map_err(|reason| {
        TlsBundleError::Config {
            bundle: name.to_owned(),
            reason,
        }
    })?;
    Ok(material)
}

/// A TLS client config can be built from `material` with the provider, so
/// material that a client could not use is never published. Client-specific
/// hardening (the FIPS checks of `toolkit-http`) does not depend on the
/// material and is applied by the client.
fn check_client_config(
    material: &TlsMaterial,
    min_version: TlsMinVersion,
    provider: &CryptoProvider,
) -> Result<(), String> {
    #[derive(Debug)]
    struct Fixed(Arc<CertifiedKey>);
    impl rustls::client::ResolvesClientCert for Fixed {
        fn resolve(
            &self,
            _root_hint_subjects: &[&[u8]],
            _sigschemes: &[rustls::SignatureScheme],
        ) -> Option<Arc<CertifiedKey>> {
            Some(Arc::clone(&self.0))
        }
        fn has_certs(&self) -> bool {
            true
        }
    }

    let versions: &[&'static rustls::SupportedProtocolVersion] = match min_version {
        TlsMinVersion::Tls12 => &[&rustls::version::TLS13, &rustls::version::TLS12],
        TlsMinVersion::Tls13 => &[&rustls::version::TLS13],
    };
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider.clone()))
        .with_protocol_versions(versions)
        .map_err(|e| format!("the TLS provider cannot build a client config: {e}"))?
        .with_root_certificates(
            material
                .trust()
                .map_or_else(RootCertStore::empty, |trust| trust.as_ref().clone()),
        );
    drop(match material.identity() {
        Some(key) => builder.with_client_cert_resolver(Arc::new(Fixed(Arc::clone(key)))),
        None => builder.with_no_client_auth(),
    });
    Ok(())
}

fn parse_certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        // Never the error itself: it repeats the offending line of the file.
        .map_err(|e| format!("invalid PEM: {}", super::pem_error_text(&e)))?;
    if certs.is_empty() {
        return Err("contains no PEM certificate".to_owned());
    }
    Ok(certs)
}

/// Leaf first, then each certificate's issuer.
fn check_chain_order(fields: &[x509::CertFields<'_>]) -> Result<(), String> {
    for (i, pair) in fields.windows(2).enumerate() {
        if pair[0].issuer != pair[1].subject {
            return Err(format!(
                "certificate chain is out of order: certificate #{i} was not issued by \
                 certificate #{} (expected the leaf first, then its issuers)",
                i + 1
            ));
        }
    }
    Ok(())
}

fn check_validity(leaf: &x509::CertFields<'_>, now: SystemTime) -> Result<SystemTime, String> {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let not_before = UNIX_EPOCH + leaf.not_before;
    let not_after = UNIX_EPOCH + leaf.not_after;
    if now < leaf.not_before {
        return Err(format!(
            "leaf certificate is not valid yet (not before {})",
            unix_seconds(not_before)
        ));
    }
    if now > leaf.not_after {
        return Err(format!(
            "leaf certificate has expired (not after {})",
            unix_seconds(not_after)
        ));
    }
    Ok(not_after)
}

fn unix_seconds(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("unix time {secs}")
}

/// Whether `key` is the private key of the leaf.
///
/// rustls compares the SPKI when the provider can export the public key. A
/// provider that cannot (the macOS corecrypto FIPS provider, for one) gets a
/// proof of possession instead: a signature by the key, verified against the
/// leaf's public key with the provider's own verification algorithms.
///
/// # Errors
/// Why the key is refused. The messages come from certificate parsing, the
/// provider or this function, never from key bytes.
fn key_matches(
    chain: &[CertificateDer<'static>],
    key: &Arc<dyn SigningKey>,
    leaf: &x509::CertFields<'_>,
    provider: &CryptoProvider,
) -> Result<(), String> {
    use rustls::{Error, InconsistentKeys};

    match CertifiedKey::new(chain.to_vec(), Arc::clone(key)).keys_match() {
        Ok(()) => Ok(()),
        Err(Error::InconsistentKeys(InconsistentKeys::Unknown)) => {
            proves_possession(key.as_ref(), leaf, provider)
        }
        Err(Error::InconsistentKeys(InconsistentKeys::KeyMismatch)) => Err(KEY_MISMATCH.to_owned()),
        Err(e) => Err(format!(
            "cannot compare the private key with the leaf certificate: {e}"
        )),
    }
}

const KEY_MISMATCH: &str = "the private key does not match the leaf certificate";

/// Sign a fixed message with `key` and verify it against the leaf's public
/// key.
///
/// # Errors
/// Why possession is not proven: no common signature scheme, signing failed,
/// the key type does not fit the leaf's key algorithm, or the signature does
/// not verify (a different key).
fn proves_possession(
    key: &dyn SigningKey,
    leaf: &x509::CertFields<'_>,
    provider: &CryptoProvider,
) -> Result<(), String> {
    const MESSAGE: &[u8] = b"cf-gears TLS bundle key check";
    let mapping = provider.signature_verification_algorithms.mapping;
    let schemes: Vec<_> = mapping.iter().map(|(scheme, _)| *scheme).collect();
    let signer = key.choose_scheme(&schemes).ok_or_else(|| {
        "the private key supports no signature scheme the TLS provider can verify".to_owned()
    })?;
    let signature = signer
        .sign(MESSAGE)
        .map_err(|e| format!("signing with the private key failed: {e}"))?;
    let scheme = signer.scheme();
    let mut candidates = mapping
        .iter()
        .filter(|(s, _)| *s == scheme)
        .flat_map(|(_, algs)| algs.iter())
        .filter(|alg| alg.public_key_alg_id().as_ref() == leaf.spki_algorithm)
        .peekable();
    if candidates.peek().is_none() {
        return Err(format!(
            "{KEY_MISMATCH}: the key signs with {scheme:?}, which does not fit the leaf's \
             public key algorithm"
        ));
    }
    if candidates.any(|alg| {
        alg.verify_signature(leaf.spki_key, MESSAGE, &signature)
            .is_ok()
    }) {
        Ok(())
    } else {
        Err(KEY_MISMATCH.to_owned())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "bundle_tests.rs"]
mod bundle_tests;
