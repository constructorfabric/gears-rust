//! [`CredentialClients`]: the GitHub client of each credential a sync names
//! (gears-rust#5970).
//!
//! The secret is read from the credential store on every call, as the
//! caller, so a rotated token reaches the next sync and the store's own
//! rules decide who may use it. Clients are kept per token, in a bounded
//! map, so one token keeps one HTTP connection pool and one rate-limit
//! admission controller (ADR-0003) however many syncs use it; the map
//! holds the token's SHA-256, never the token.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use async_trait::async_trait;
use credstore_sdk::{
    CredStoreClientV2, CredStoreError, Credential, Secret, SecretRef, SecretValidator, SharingMode,
};
use github_mirror_sdk::CredentialRef;
use tokio::sync::Semaphore;
use toolkit_security::SecurityContext;
use toolkit_utils::SecretString;

use crate::domain::error::DomainError;
use crate::domain::ports::credentials::GithubCredentials;
use crate::domain::ports::github::GithubPort;
use crate::infra::github::cache::HttpCache;
use crate::infra::github::client::GithubClient;
use crate::infra::github::rate_limit::TokenFingerprint;

/// How each credential's client is built: the settings the gear's own
/// client is built with.
pub struct ClientSettings {
    pub api_base_url: String,
    pub cache: Arc<dyn HttpCache>,
    /// The request permits every client shares.
    pub permits: Arc<Semaphore>,
    /// How many permits `permits` holds.
    pub max_concurrent_requests: NonZeroUsize,
}

struct Kept {
    client: Arc<GithubClient>,
    used: Instant,
}

/// One GitHub client per token, at most `capacity` of them kept.
///
/// When a new token would pass the bound, the client used longest ago is
/// dropped from the map. A sync still holding it keeps using it, and a
/// weak index finds it again: the next sync with that token gets the same
/// client while any sync holds it, so the token keeps one controller.
/// Only a client nobody holds any more is forgotten.
pub struct CredentialClients {
    credstore: Arc<dyn CredStoreClientV2>,
    settings: ClientSettings,
    capacity: NonZeroUsize,
    clients: Mutex<Clients>,
}

#[derive(Default)]
struct Clients {
    kept: HashMap<TokenFingerprint, Kept>,
    /// Every client built and still alive somewhere, kept or not.
    live: HashMap<TokenFingerprint, Weak<GithubClient>>,
}

impl Clients {
    /// The client for `fingerprint`, kept or still held by a sync; marked
    /// used at `now` and kept again.
    fn find(
        &mut self,
        fingerprint: &TokenFingerprint,
        now: Instant,
        capacity: NonZeroUsize,
    ) -> Option<Arc<GithubClient>> {
        if let Some(kept) = self.kept.get_mut(fingerprint) {
            kept.used = now;
            return Some(Arc::clone(&kept.client));
        }
        let client = self.live.get(fingerprint)?.upgrade()?;
        self.keep(fingerprint.clone(), Arc::clone(&client), now, capacity);
        Some(client)
    }

    /// Keep `client`, dropping the client used longest ago past `capacity`.
    fn keep(
        &mut self,
        fingerprint: TokenFingerprint,
        client: Arc<GithubClient>,
        now: Instant,
        capacity: NonZeroUsize,
    ) {
        while self.kept.len() >= capacity.get() {
            let Some(oldest) = self
                .kept
                .iter()
                .min_by_key(|(_, kept)| kept.used)
                .map(|(fingerprint, _)| fingerprint.clone())
            else {
                break;
            };
            self.kept.remove(&oldest);
        }
        self.live.retain(|_, client| client.strong_count() > 0);
        self.live
            .insert(fingerprint.clone(), Arc::downgrade(&client));
        self.kept.insert(fingerprint, Kept { client, used: now });
    }
}

impl CredentialClients {
    #[must_use]
    pub fn new(
        credstore: Arc<dyn CredStoreClientV2>,
        settings: ClientSettings,
        capacity: NonZeroUsize,
    ) -> Self {
        Self {
            credstore,
            settings,
            capacity,
            clients: Mutex::new(Clients::default()),
        }
    }

    /// How many clients the map keeps now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().kept.len()
    }

    /// Whether the map keeps no client.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().kept.is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Clients> {
        self.clients.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the secret `reference` names, as `ctx`: the record first, for its
    /// sharing mode (the value does not carry it), then the value. The caller
    /// needs both `read` and `read_secret`. A value served under another
    /// record than the one checked is refused: a private record created
    /// between the two reads would otherwise slip past the sharing check.
    async fn token(
        &self,
        ctx: &SecurityContext,
        reference: &CredentialRef,
    ) -> Result<SecretString, DomainError> {
        let key = SecretRef::new(reference.key.clone()).map_err(|e| DomainError::Validation {
            field: "credential_key".to_owned(),
            message: format!("not a credential-store key: {}", CredStoreError::from(e)),
        })?;
        let no_secret = || DomainError::Validation {
            field: "credential_key".to_owned(),
            message: format!(
                "the credential store holds no secret `{}` the caller can read",
                reference.key
            ),
        };
        let record = self
            .credstore
            .get_record(ctx, &key)
            .await
            .map_err(|e| store_error(&reference.key, &CredStoreError::from(e)))?
            .ok_or_else(no_secret)?;
        if matches!(record.sharing, SharingMode::Private) {
            return Err(DomainError::Validation {
                field: "credential_key".to_owned(),
                message: format!(
                    "the secret `{}` is private to its owner; a sync needs a secret shared with the tenant",
                    reference.key
                ),
            });
        }
        let found = self
            .credstore
            .get_secret(ctx, &key)
            .await
            .map_err(|e| store_error(&reference.key, &CredStoreError::from(e)))?
            .ok_or_else(no_secret)?;
        if !same_record(&record, &found) {
            return Err(DomainError::Unavailable {
                message: format!(
                    "the credential `{}` changed while it was being read; try again",
                    reference.key
                ),
                retry_after_secs: None,
            });
        }
        let token = std::str::from_utf8(found.secret.as_bytes())
            .ok()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| DomainError::Validation {
                field: "credential_key".to_owned(),
                message: format!(
                    "the secret `{}` is empty or not text, so it holds no GitHub token",
                    reference.key
                ),
            })?;
        Ok(SecretString::new(token))
    }

    /// The client for `token`: the one kept or still in use, else built.
    fn client(&self, token: SecretString) -> Result<Arc<GithubClient>, DomainError> {
        let fingerprint = TokenFingerprint::of(token.expose());
        if let Some(client) = self
            .lock()
            .find(&fingerprint, Instant::now(), self.capacity)
        {
            return Ok(client);
        }
        // Built outside the lock: building a client sets up its HTTP pool.
        let settings = &self.settings;
        let built = Arc::new(
            GithubClient::with_cache(
                settings.api_base_url.clone(),
                Some(token),
                Arc::clone(&settings.cache),
            )?
            .with_shared_permits(
                Arc::clone(&settings.permits),
                settings.max_concurrent_requests,
            ),
        );
        let now = Instant::now();
        let mut clients = self.lock();
        // Another sync may have built one for the same token meanwhile; the
        // first one wins, so the token keeps a single controller.
        if let Some(client) = clients.find(&fingerprint, now, self.capacity) {
            return Ok(client);
        }
        clients.keep(fingerprint, Arc::clone(&built), now, self.capacity);
        Ok(built)
    }
}

/// Whether `secret` was served under the state of the caller's own record
/// that `record` shows. Without an own record both reads resolved to an
/// ancestor's one, which is never private.
fn same_record(record: &Credential, secret: &Secret) -> bool {
    match (&record.own, &secret.validator) {
        (Some(own), SecretValidator::Strong(validator)) => own.validator == *validator,
        (None, SecretValidator::Weak(_)) => true,
        _ => false,
    }
}

/// What a failed credential-store read becomes. The store's own text names
/// no secret value, and is redacted on the way out regardless.
fn store_error(key: &str, error: &CredStoreError) -> DomainError {
    match error {
        CredStoreError::PermissionDenied => {
            DomainError::Forbidden(format!("the caller may not read the credential `{key}`"))
        }
        CredStoreError::SecretExpired => DomainError::Validation {
            field: "credential_key".to_owned(),
            message: format!("the secret `{key}` has expired"),
        },
        CredStoreError::NotFound => DomainError::Validation {
            field: "credential_key".to_owned(),
            message: format!("the credential store holds no secret `{key}` the caller can read"),
        },
        other => DomainError::Unavailable {
            message: format!(
                "the credential store could not be read for `{key}`: {}",
                crate::redact::redacted(&other.to_string())
            ),
            retry_after_secs: None,
        },
    }
}

#[async_trait]
impl GithubCredentials for CredentialClients {
    async fn client_for(
        &self,
        ctx: &SecurityContext,
        reference: &CredentialRef,
    ) -> Result<Arc<dyn GithubPort>, DomainError> {
        let token = self.token(ctx, reference).await?;
        let client: Arc<dyn GithubPort> = self.client(token)?;
        Ok(client)
    }
}

#[cfg(test)]
#[path = "credentials_tests.rs"]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a panic in these tests is the failure report"
)]
mod credentials_tests;
