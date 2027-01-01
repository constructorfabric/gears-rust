//! Tokens kept until shortly before they expire.

use std::num::NonZeroUsize;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use lru::LruCache;
use tokio::time::Instant;
use toolkit_macros::domain_model;
use toolkit_security::crypto::hash::Sha256;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::TokenRequest;

/// The most a cached token's time stays short of its expiry, so that a token
/// about to expire is not used while the request is in flight.
const EXPIRY_MARGIN: Duration = Duration::from_secs(30);

/// What a cached token is good for: the calling tenant, and every part of
/// the exchange, the credentials included. Neither another tenant nor a
/// caller with other credentials gets the token, and a rotated password is
/// used at once. A digest, so that the cache holds no password.
#[domain_model]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey([u8; 32]);

impl CacheKey {
    /// The key of `request`, sent for `tenant`.
    pub fn new(tenant: Uuid, request: &TokenRequest<'_>) -> Self {
        let mut hash = Sha256::new();
        hash.update(tenant.as_bytes());
        for part in [
            Some(request.endpoint.as_str()),
            request.service,
            request.scope,
            Some(request.authorization),
        ] {
            // Tagged and length-prefixed: no two requests hash the same bytes.
            hash.update([u8::from(part.is_some())]);
            let part = part.unwrap_or_default();
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        Self(hash.finalize())
    }
}

/// How long a token of `lifetime` stays usable after an exchange that took
/// `elapsed`. The endpoint may have issued it at any point of the exchange,
/// so all of it counts as spent. The margin is at most half of the rest: a
/// short-lived token is cached too.
pub fn usable_for(lifetime: Duration, elapsed: Duration) -> Duration {
    let left = lifetime.saturating_sub(elapsed);
    left.saturating_sub(EXPIRY_MARGIN.min(left / 2))
}

#[domain_model]
struct Entry {
    token: Zeroizing<String>,
    expires_at: Instant,
}

/// A bounded cache; the least recently used token leaves first.
#[domain_model]
pub struct TokenCache {
    entries: Mutex<LruCache<CacheKey, Entry>>,
    max_ttl: Duration,
}

impl TokenCache {
    /// A cache of at most `capacity` tokens, each kept for at most `max_ttl`.
    pub fn new(capacity: NonZeroUsize, max_ttl: Duration) -> Self {
        // Bounded after the fact: `new` would reserve the whole capacity.
        let mut entries = LruCache::unbounded();
        entries.resize(capacity);
        Self {
            entries: Mutex::new(entries),
            max_ttl,
        }
    }

    /// The token under `key`, unless it is about to expire.
    pub fn get(&self, key: &CacheKey) -> Option<Zeroizing<String>> {
        let mut entries = self.lock();
        let entry = entries.get(key)?;
        if entry.expires_at > Instant::now() {
            return Some(entry.token.clone());
        }
        entries.pop(key);
        None
    }

    /// Keep `token` for `ttl`, at most the configured limit.
    pub fn put(&self, key: CacheKey, token: Zeroizing<String>, ttl: Duration) {
        let ttl = ttl.min(self.max_ttl);
        if ttl.is_zero() {
            return;
        }
        let Some(expires_at) = Instant::now().checked_add(ttl) else {
            return;
        };
        self.lock().put(key, Entry { token, expires_at });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LruCache<CacheKey, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "cache_tests.rs"]
mod tests;
