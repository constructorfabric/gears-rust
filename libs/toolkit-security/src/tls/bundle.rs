//! TLS bundles (ADR-0013, `cpt-cf-adr-encryption-between-processes`).
//!
//! A bundle is a named set of PEM files: an identity (certificate chain and
//! private key) and a trust set (`ca`). [`TlsBundle::load`] reads and
//! validates the files; [`TlsBundle::reload_if_changed`] re-reads them and
//! swaps in the new material only when it validates. Readers take one
//! immutable [`TlsMaterial`] snapshot, so identity and trust always come from
//! the same generation of files.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
}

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
    /// The files changed but do not validate; the previous material stays.
    Failed(TlsBundleError),
}

/// Change detection of the reloader: the content of the files, compared
/// byte for byte (three small files; no hash, so loading does not depend on
/// the application crypto backend).
struct ReloadState {
    /// Content of the files in use.
    current: Files,
    /// Content that last failed, so it is logged and counted once.
    failed: Option<Files>,
}

/// A loaded, reloadable bundle. Share it as `Arc<TlsBundle>`.
pub struct TlsBundle {
    name: String,
    spec: TlsBundleSpec,
    provider: Arc<CryptoProvider>,
    material: RwLock<Arc<TlsMaterial>>,
    reload: Mutex<ReloadState>,
    reload_failures: AtomicU64,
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
    /// ([`super::tls_provider`]: the installed one, or the FIPS/platform
    /// provider of this build).
    ///
    /// # Errors
    /// See [`Self::load_with`].
    pub fn load(name: &str, spec: TlsBundleSpec) -> Result<Arc<Self>, TlsBundleError> {
        Self::load_with(name, spec, super::tls_provider(), SystemTime::now())
    }

    /// Load and validate `spec`, checking the key against `provider` and the
    /// leaf validity against `now`.
    ///
    /// # Errors
    /// [`TlsBundleError::Config`] when `certificate` and `private_key` are not
    /// set together or the bundle has neither an identity nor `ca`;
    /// [`TlsBundleError::Read`] for an unreadable file;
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
        let files = read_files(name, &spec)?;
        let material = validate(name, &spec, &files, &provider, now, 1)?;
        Ok(Arc::new(Self {
            name: name.to_owned(),
            spec,
            provider,
            material: RwLock::new(Arc::new(material)),
            reload: Mutex::new(ReloadState {
                current: files,
                failed: None,
            }),
            reload_failures: AtomicU64::new(0),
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

    /// How many reloads failed since the bundle was loaded. Content that keeps
    /// failing is counted once.
    #[must_use]
    pub fn reload_failures(&self) -> u64 {
        self.reload_failures.load(Ordering::Relaxed)
    }

    /// Re-read the files; when their content changed and validates, swap the
    /// new material in. A failure keeps the previous material, is logged with
    /// the bundle and file (never key bytes) and counted in
    /// [`Self::reload_failures`].
    ///
    /// Blocking file I/O: call it from a blocking context. Meant for one
    /// caller at a time (the bundle's reloader).
    pub fn reload_if_changed(&self, now: SystemTime) -> ReloadOutcome {
        let files = match read_files(&self.name, &self.spec) {
            Ok(files) => files,
            Err(err) => return self.fail(None, err),
        };
        {
            let state = self.reload.lock().unwrap_or_else(PoisonError::into_inner);
            if state.current == files || state.failed.as_ref() == Some(&files) {
                return ReloadOutcome::Unchanged;
            }
        }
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
                *self
                    .material
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = Arc::new(material);
                let mut state = self.reload.lock().unwrap_or_else(PoisonError::into_inner);
                state.current = files;
                state.failed = None;
                tracing::info!(bundle = %self.name, generation, "TLS bundle reloaded");
                ReloadOutcome::Reloaded { generation }
            }
            Err(err) => self.fail(Some(files), err),
        }
    }

    fn fail(&self, files: Option<Files>, err: TlsBundleError) -> ReloadOutcome {
        if let Some(files) = files {
            self.reload
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .failed = Some(files);
        }
        self.reload_failures.fetch_add(1, Ordering::Relaxed);
        tracing::error!(
            bundle = %self.name,
            error = %err,
            "TLS bundle reload failed; keeping the previous material"
        );
        ReloadOutcome::Failed(err)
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
        let signing_key = provider
            .key_provider
            .load_private_key(key_der)
            .map_err(|_| {
                key_err("the TLS provider refuses this private key (unsupported type or size)")
            })?;
        if !key_matches(&chain, &signing_key, leaf, provider) {
            return Err(key_err(
                "the private key does not match the leaf certificate",
            ));
        }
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

    Ok(TlsMaterial {
        generation,
        identity,
        trust,
        trust_certificates,
        leaf_not_after,
    })
}

fn parse_certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("invalid PEM: {e}"))?;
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
fn key_matches(
    chain: &[CertificateDer<'static>],
    key: &Arc<dyn SigningKey>,
    leaf: &x509::CertFields<'_>,
    provider: &CryptoProvider,
) -> bool {
    use rustls::{Error, InconsistentKeys};

    match CertifiedKey::new(chain.to_vec(), Arc::clone(key)).keys_match() {
        Ok(()) => true,
        Err(Error::InconsistentKeys(InconsistentKeys::Unknown)) => {
            proves_possession(key.as_ref(), leaf, provider)
        }
        Err(_) => false,
    }
}

fn proves_possession(
    key: &dyn SigningKey,
    leaf: &x509::CertFields<'_>,
    provider: &CryptoProvider,
) -> bool {
    const MESSAGE: &[u8] = b"cf-gears TLS bundle key check";
    let mapping = provider.signature_verification_algorithms.mapping;
    let schemes: Vec<_> = mapping.iter().map(|(scheme, _)| *scheme).collect();
    let Some(signer) = key.choose_scheme(&schemes) else {
        return false;
    };
    let Ok(signature) = signer.sign(MESSAGE) else {
        return false;
    };
    let scheme = signer.scheme();
    mapping
        .iter()
        .filter(|(s, _)| *s == scheme)
        .flat_map(|(_, algs)| algs.iter())
        .any(|alg| {
            alg.public_key_alg_id().as_ref() == leaf.spki_algorithm
                && alg
                    .verify_signature(leaf.spki_key, MESSAGE, &signature)
                    .is_ok()
        })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "bundle_tests.rs"]
mod bundle_tests;
