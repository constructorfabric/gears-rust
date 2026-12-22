//! Native cache over the `ClusterCacheEntry` custom resource (DESIGN.md §6).
//!
//! [`K8sCache`] implements [`ClusterCacheBackend`] over one namespaced
//! `ClusterCacheEntry` per key. The version the contract wants lives in
//! `spec.version` — this plugin's own monotonic counter, never
//! `metadata.resourceVersion` (§2.7) — so it starts at 1 and resets to 1 on
//! delete-and-recreate. `metadata.resourceVersion` is used only as the guarded-write
//! precondition (§2.7). The **read path** fences expiry with a guarded delete
//! before reporting absence (§6.2). Background reclamation uses the deadline-armed
//! [`sweeper`]; a single shared [`watch`]er fans every subscriber out in process
//! (§6.3); and `scan_prefix` is a paginated list (§6.4).
//!
//! The pure pieces carry the L1 coverage: version arithmetic and read-path expiry
//! here, the [`watch`] registry + event mapping, the [`sweeper`] heap, and the
//! [`scan`] filter. Real-server behaviour is Phase 6.

mod scan;
mod sweeper;
mod watch;

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use kube::Api;
use kube::runtime::watcher;
use lru::LruCache;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use cluster_sdk::ClusterError;
use cluster_sdk::cache::{
    CacheConsistency, CacheEntry, CacheFeatures, CacheWatch, ClusterCacheBackend, PutRequest, Ttl,
};

use crate::client::ResolvedClient;
use crate::config::{K8sCacheConfig, ReadMode};
use crate::crd::{ClusterCacheEntry, ClusterCacheEntrySpec};
use crate::guarded::{self, CallSite, Created, Replaced};
use crate::k8s_error;
use crate::naming::{
    self, ANNOTATION_NAME, LABEL_MANAGED_BY, LABEL_PRIMITIVE, MANAGED_BY_VALUE, Seg,
};

use self::watch::{CacheRegistry, key_of};

/// The in-flight event buffer for each [`CacheWatch`] (§6.3).
const WATCH_BUFFER: usize = 32;

// Keep the fast path bounded independently of cache size and exclude large values.
const CAS_HINT_CAPACITY: usize = 4096;
const MAX_CAS_HINT_BYTES: usize = 8192;

// See toolkit-oop ADR-0011 for the directory's clock synchronization requirement.
const LEASE_CLOCK_MARGIN_MS: u64 = 1_000;
const PREPARED_CAS: &str = "cluster.cf-gears.io/prepared-cas";

// Allow part of the one-second clock budget for uncertainty in detecting a step.
// Compare elapsed times so an unchanged absolute offset remains an operational
// synchronization prerequisite rather than something this process can measure.
const MAX_CLOCK_DRIFT: Duration = Duration::from_millis(250);
const CLOCK_STARTUP_ATTEMPTS: usize = 3;

struct ClockSample {
    before: Instant,
    wall: Timestamp,
    after: Instant,
}

impl ClockSample {
    fn now() -> Self {
        let before = Instant::now();
        let wall = Timestamp::now();
        let after = Instant::now();
        Self {
            before,
            wall,
            after,
        }
    }

    fn is_precise(&self) -> bool {
        self.after.duration_since(self.before) < MAX_CLOCK_DRIFT
    }
}

struct DeadlineClock {
    startup: ClockSample,
    stepped: AtomicBool,
}

impl DeadlineClock {
    fn new() -> Result<Self, ClusterError> {
        Self::initialize(ClockSample::now)
    }

    fn initialize(mut sample: impl FnMut() -> ClockSample) -> Result<Self, ClusterError> {
        let startup = (0..CLOCK_STARTUP_ATTEMPTS)
            .map(|_| sample())
            .find(ClockSample::is_precise)
            .ok_or_else(|| ClusterError::Provider {
                kind: cluster_sdk::ProviderErrorKind::Other,
                message: format!(
                    "could not sample the Kubernetes deadline clock after {CLOCK_STARTUP_ATTEMPTS} attempts"
                ),
            })?;
        Ok(Self {
            startup,
            stepped: AtomicBool::new(false),
        })
    }

    fn trusted(&self) -> bool {
        self.check(&ClockSample::now())
    }

    fn check(&self, sample: &ClockSample) -> bool {
        if self.stepped.load(Ordering::Acquire) {
            return false;
        }
        // The wall read can occur anywhere within each monotonic interval.
        // An interrupted sample is temporarily uncertain and cannot authorize
        // a mutation, but on its own does not indicate a clock step.
        if !sample.is_precise() {
            return false;
        }
        let earliest = sample.before.saturating_duration_since(self.startup.after);
        let latest = sample.after.saturating_duration_since(self.startup.before);
        let wall = sample.wall.duration_since(self.startup.wall);
        let stepped = if wall.is_negative() {
            wall.unsigned_abs() > MAX_CLOCK_DRIFT.saturating_sub(earliest)
        } else {
            let wall = wall.unsigned_abs();
            wall < earliest.saturating_sub(MAX_CLOCK_DRIFT) || wall > latest + MAX_CLOCK_DRIFT
        };
        if stepped && !self.stepped.swap(true, Ordering::AcqRel) {
            tracing::error!(
                "cluster.provider.cache_deadline_clock_untrusted: Kubernetes cache clock lost synchronization; restart after restoring clock synchronization"
            );
        }
        !self.stepped.load(Ordering::Acquire)
    }

    fn trusted_now(&self) -> Result<Timestamp, ClusterError> {
        let sample = ClockSample::now();
        if self.check(&sample) {
            Ok(sample.wall)
        } else {
            Err(ClusterError::Provider {
                kind: cluster_sdk::ProviderErrorKind::Other,
                message: "Kubernetes clock is untrusted for deadline-guarded CAS".to_owned(),
            })
        }
    }
}

fn clear_prepared_cas(entry: &mut ClusterCacheEntry) {
    if let Some(annotations) = &mut entry.metadata.annotations {
        annotations.remove(PREPARED_CAS);
    }
}

/// Whether the entry's `expiresAt` deadline has passed as of `now` (§6.2).
///
/// Absent (`Ttl::Indefinite`) never expires. A malformed deadline is treated as
/// **not** expired — a corrupt object is not silently dropped from a read; the
/// canary and the CRD schema are what keep the field well-formed.
#[must_use]
pub fn is_expired(expires_at: Option<&str>, now: Timestamp) -> bool {
    expires_at
        .and_then(|s| s.parse::<Timestamp>().ok())
        .is_some_and(|deadline| deadline <= now)
}

/// The next version after `prev`: `prev + 1`, saturating (§2.7). A mutating write
/// always strictly increases the version, so an identical-value `put` still bumps it.
#[must_use]
pub fn next_version(prev: u64) -> u64 {
    prev.saturating_add(1)
}

/// The absolute `expiresAt` a write records for `ttl`, on the writer's clock (the
/// one documented clock-skew exception, §6.2). `Ok(None)` for [`Ttl::Indefinite`].
///
/// # Errors
///
/// [`ClusterError::InvalidConfig`] when `now + ttl` cannot be represented as an
/// absolute timestamp. A silent `unwrap_or(now)` fallback here would record an
/// expiry of *now*, so a caller asking to keep an entry effectively forever would
/// instead get one that reads as already expired — the opposite of the request.
pub fn expiry_deadline(ttl: Ttl, now: Timestamp) -> Result<Option<String>, ClusterError> {
    match ttl {
        Ttl::Of(duration) => {
            let secs = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
            // `SignedDuration::new` only panics when `|nanos| >= 1s`, and
            // `subsec_nanos()` is always below that, so this cannot panic.
            let signed =
                SignedDuration::new(secs, i32::try_from(duration.subsec_nanos()).unwrap_or(0));
            let deadline = now
                .checked_add(signed)
                .map_err(|_| ClusterError::InvalidConfig {
                    reason: format!(
                        "TTL of {}s cannot be represented as an absolute timestamp from {now}; it \
                     exceeds the maximum expressible deadline (DESIGN.md 6.2)",
                        duration.as_secs()
                    ),
                })?;
            Ok(Some(deadline.to_string()))
        }
        Ttl::Indefinite => Ok(None),
    }
}

/// Shared runtime for the cache backend.
struct CacheRuntime {
    client: kube::Client,
    namespace: String,
    lease_prefix: String,
    request_timeout: Duration,
    deadline_clock: DeadlineClock,
    read_mode: ReadMode,
    /// Whether the shared watcher is running (`cache_watch`). When `false` no task
    /// feeds the registry, so `features()` must report no watch support and
    /// `watch`/`watch_prefix` must reject rather than hand back a channel that
    /// would never receive an event.
    cache_watch: bool,
    max_value_bytes: usize,
    put_max_retries: u8,
    /// Ceiling for the jittered backoff between `put`/`put_if_absent` retry rounds,
    /// so N instances racing one contended key do not retry in lock-step (§6.1).
    max_acquire_backoff: Duration,
    registry: Arc<CacheRegistry>,
    /// Recent API objects are used only to attempt a `resourceVersion`-guarded CAS.
    cas_hints: Mutex<LruCache<String, Arc<[u8]>>>,
    /// Commands to the sweeper task (arm/disarm), `None` when the watcher-driven
    /// sweeper is disabled (`cache_watch: false` uses a periodic scan instead).
    sweep_tx: Option<mpsc::UnboundedSender<SweepCmd>>,
    // The cache's contract signals (`cluster.cache.*`) are emitted by the
    // `InstrumentedCache` decorator the handle wraps this backend in (DESIGN.md §8),
    // so the backend itself carries no metrics sink — unlike the native lock/leader
    // backends, whose signals have no decorator equivalent.
}

/// A command to the sweeper task (§6.2).
enum SweepCmd {
    /// Arm `key` to be reclaimed at `at`.
    Arm { key: String, at: Timestamp },
    /// Cancel any pending sweep of `key` (deleted, or written indefinite).
    Disarm { key: String },
}

impl CacheRuntime {
    fn api(&self) -> Api<ClusterCacheEntry> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn object_name(&self, key: &str) -> String {
        naming::lease_name(&self.lease_prefix, Seg::Cache, key)
    }

    /// The namespace-wide selector also returns cache objects from other
    /// configured prefixes. Trust the annotated key only for our mapped name.
    fn owned_key(&self, entry: &ClusterCacheEntry) -> Option<String> {
        key_of(entry)
            .filter(|key| entry.metadata.name.as_deref() == Some(self.object_name(key).as_str()))
    }

    async fn timed<T, F>(&self, ctx: &'static str, fut: F) -> Result<T, ClusterError>
    where
        F: std::future::Future<Output = Result<T, ClusterError>>,
    {
        match tokio::time::timeout(self.request_timeout, fut).await {
            Ok(result) => result,
            Err(_) => Err(k8s_error::timeout(ctx)),
        }
    }

    /// Sleeps a jittered backoff before the next `put`/`put_if_absent` retry round, so
    /// racing writers on one contended key do not spin in lock-step (§6.1).
    async fn backoff(&self) {
        tokio::time::sleep(crate::backoff::jittered_backoff(self.max_acquire_backoff)).await;
    }

    /// Reads the raw object for `key`, `None` on 404.
    async fn read_raw(&self, key: &str) -> Result<Option<ClusterCacheEntry>, ClusterError> {
        let api = self.api();
        let name = self.object_name(key);
        self.timed("get cache entry", async {
            match api.get(&name).await {
                Ok(entry) => Ok(Some(entry)),
                Err(err) if guarded::is_object_not_found(&err, &name) => Ok(None),
                Err(err) => Err(k8s_error::map_kube_error(&err)),
            }
        })
        .await
    }

    /// A guarded delete must win before a reader can expose expiry. A losing delete
    /// leaves an in-flight write free to renew the key, so re-read the current object.
    async fn read_live(&self, key: &str) -> Result<Option<ClusterCacheEntry>, ClusterError> {
        for attempt in 0..=u32::from(self.put_max_retries) + 1 {
            let Some(entry) = self.read_raw(key).await? else {
                return Ok(None);
            };
            if entry.metadata.deletion_timestamp.is_some() {
                // Kubernetes has already fenced the previous resourceVersion.
                // Finalizers can delay physical removal but cannot cancel deletion.
                return Ok(None);
            }
            if !is_expired(entry.spec.expires_at.as_deref(), Timestamp::now()) {
                return Ok(Some(entry));
            }
            if attempt <= u32::from(self.put_max_retries) && self.fence_expiry(&entry).await? {
                return Ok(None);
            }
        }
        Err(ClusterError::Provider {
            kind: cluster_sdk::ProviderErrorKind::ResourceExhausted,
            message: format!("could not fence expiry of cache key `{key}` under contention"),
        })
    }

    async fn fence_expiry(&self, entry: &ClusterCacheEntry) -> Result<bool, ClusterError> {
        let now = self.deadline_clock.trusted_now()?;
        if !is_expired(entry.spec.expires_at.as_deref(), now) {
            return Ok(false);
        }
        let name = entry
            .metadata
            .name
            .as_deref()
            .ok_or_else(|| ClusterError::Provider {
                kind: cluster_sdk::ProviderErrorKind::Other,
                message: "cannot fence expiry of an unnamed cache object".to_owned(),
            })?;
        self.timed(
            "fence expired cache entry",
            guarded::delete(&self.api(), name, &entry.metadata),
        )
        .await
    }

    fn remember_cas_hint(&self, key: &str, entry: &ClusterCacheEntry) {
        let encoded = if entry.spec.value.len() <= MAX_CAS_HINT_BYTES
            && entry
                .metadata
                .resource_version
                .as_ref()
                .is_some_and(|rv| !rv.is_empty())
        {
            serde_json::to_vec(entry)
                .ok()
                .filter(|bytes| bytes.len() <= MAX_CAS_HINT_BYTES)
        } else {
            None
        };
        let mut hints = self
            .cas_hints
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(encoded) = encoded {
            hints.put(key.to_owned(), encoded.into());
        } else {
            hints.pop(key);
        }
    }

    fn matching_cas_hint(&self, key: &str, expected: &[u8]) -> Option<ClusterCacheEntry> {
        let encoded = self
            .cas_hints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()?;
        let entry: ClusterCacheEntry = serde_json::from_slice(&encoded).ok()?;
        if entry.metadata.deletion_timestamp.is_some()
            || is_expired(entry.spec.expires_at.as_deref(), Timestamp::now())
            || entry.spec.to_cache_entry().ok()?.value != expected
        {
            return None;
        }
        Some(entry)
    }

    async fn replace_cas(
        &self,
        key: &str,
        mut current: ClusterCacheEntry,
        new_value: &[u8],
        ttl: Ttl,
    ) -> Result<Replaced<ClusterCacheEntry>, ClusterError> {
        let api = self.api();
        let name = self.object_name(key);
        let previous_expiry = current
            .spec
            .expires_at
            .as_deref()
            .and_then(|expiry| expiry.parse::<Timestamp>().ok());
        let version = next_version(u64::try_from(current.spec.version).unwrap_or(0));
        current.spec =
            ClusterCacheEntrySpec::new(new_value, version, expiry_deadline(ttl, Timestamp::now())?);
        clear_prepared_cas(&mut current);
        let mut timeout = self.request_timeout;
        if let Some(deadline) = previous_expiry {
            let now = Timestamp::now();
            if deadline <= now {
                return Ok(Replaced::Conflict);
            }
            timeout = timeout.min(deadline.duration_since(now).unsigned_abs());
        }
        // Bound how long we wait, but allow an unknown outcome on timeout. A client
        // deadline cannot cancel an update the API server is already committing.
        tokio::time::timeout(
            timeout,
            guarded::replace(&api, &name, &current, CallSite::CompareAndSwap),
        )
        .await
        .map_err(|_| k8s_error::timeout("compare_and_swap cache value"))?
    }

    /// The annotation alone carries no evidence of acceptance. Only a timely
    /// response with the changed resourceVersion and this attempt's token does.
    async fn prepare_cas(
        &self,
        key: &str,
        mut current: ClusterCacheEntry,
        deadline: Timestamp,
    ) -> Result<Replaced<ClusterCacheEntry>, ClusterError> {
        let now = self.deadline_clock.trusted_now()?;
        if deadline <= now || is_expired(current.spec.expires_at.as_deref(), now) {
            return Ok(Replaced::Conflict);
        }
        let Some(uid) = current
            .metadata
            .uid
            .as_deref()
            .filter(|uid| !uid.is_empty())
        else {
            return Ok(Replaced::Conflict);
        };
        let Some(version) = current
            .metadata
            .resource_version
            .as_deref()
            .filter(|rv| !rv.is_empty())
        else {
            return Ok(Replaced::Conflict);
        };
        let uid = uid.to_owned();
        let version = version.to_owned();
        let attempt = format!("{:032x}", rand::random::<u128>());
        current
            .metadata
            .annotations
            .get_or_insert_with(BTreeMap::new)
            .insert(PREPARED_CAS.to_owned(), attempt.clone());
        let api = self.api();
        let name = self.object_name(key);
        let budget = deadline.duration_since(now).unsigned_abs();
        let started = tokio::time::Instant::now();
        let prepared = tokio::time::timeout(
            budget,
            guarded::replace(&api, &name, &current, CallSite::CompareAndSwap),
        )
        .await
        .map_err(|_| k8s_error::timeout("prepare cache value CAS"))??;
        let ack_time = self.deadline_clock.trusted_now()?;
        if let Replaced::Applied(ack) = &prepared
            && (started.elapsed() >= budget
                || ack_time >= deadline
                || ack.metadata.uid.as_deref() != Some(uid.as_str())
                || ack
                    .metadata
                    .resource_version
                    .as_deref()
                    .is_none_or(|rv| rv.is_empty() || rv == version)
                || ack.metadata.deletion_timestamp.is_some()
                || ack
                    .metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get(PREPARED_CAS))
                    != Some(&attempt)
                || ack.spec != current.spec)
        {
            return Err(k8s_error::timeout("acknowledge prepared cache value CAS"));
        }
        Ok(prepared)
    }

    async fn cas_before(
        &self,
        key: &str,
        expected_value: &[u8],
        new_value: &[u8],
        ttl: Ttl,
        deadline: Timestamp,
    ) -> Result<CacheEntry, ClusterError> {
        let started = self.deadline_clock.trusted_now()?;
        let conflict = |current| ClusterError::CasConflict {
            key: key.to_owned(),
            current,
        };
        if deadline <= started {
            return Err(conflict(None));
        }
        let expiry = expiry_deadline(ttl, started)?;
        let hint = self.matching_cas_hint(key, expected_value);
        let prepared = match hint {
            Some(ref current) => self.prepare_cas(key, current.clone(), deadline).await?,
            None => Replaced::Conflict,
        };
        let mut prepared = match prepared {
            Replaced::Applied(ready) => ready,
            Replaced::Conflict | Replaced::Gone => {
                if self.deadline_clock.trusted_now()? >= deadline {
                    return Err(conflict(None));
                }
                let current = self.read_live(key).await?.ok_or_else(|| conflict(None))?;
                let entry = current.spec.to_cache_entry()?;
                if entry.value != expected_value
                    || hint.is_some_and(|hint| hint.metadata.uid != current.metadata.uid)
                {
                    self.remember_cas_hint(key, &current);
                    return Err(conflict(Some(entry)));
                }
                match self.prepare_cas(key, current, deadline).await? {
                    Replaced::Applied(ready) => ready,
                    Replaced::Conflict | Replaced::Gone => return Err(conflict(None)),
                }
            }
        };
        // This is the only publication attempt. A later GET may prove that it
        // committed but may never supply a resourceVersion for a new confirm.
        let version = next_version(u64::try_from(prepared.spec.version).unwrap_or(0));
        prepared.spec = ClusterCacheEntrySpec::new(new_value, version, expiry);
        clear_prepared_cas(&mut prepared);
        self.deadline_clock.trusted_now()?;
        match guarded::replace(
            &self.api(),
            &self.object_name(key),
            &*prepared,
            CallSite::CompareAndSwap,
        )
        .await?
        {
            Replaced::Applied(applied) => self.record_cache_write(key, &applied),
            Replaced::Conflict | Replaced::Gone => Err(conflict(None)),
        }
    }

    fn record_cache_write(
        &self,
        key: &str,
        applied: &ClusterCacheEntry,
    ) -> Result<CacheEntry, ClusterError> {
        self.remember_cas_hint(key, applied);
        self.arm_sweeper(key, applied);
        applied.spec.to_cache_entry()
    }

    /// Builds a fresh object for `key` (create path, no `resourceVersion`).
    ///
    /// # Errors
    ///
    /// Propagates [`expiry_deadline`]'s [`ClusterError::InvalidConfig`] when `ttl`
    /// cannot be represented as an absolute deadline.
    fn new_object(
        &self,
        key: &str,
        value: &[u8],
        version: u64,
        ttl: Ttl,
    ) -> Result<ClusterCacheEntry, ClusterError> {
        let spec =
            ClusterCacheEntrySpec::new(value, version, expiry_deadline(ttl, Timestamp::now())?);
        let mut object = ClusterCacheEntry::new(&self.object_name(key), spec);
        object.metadata.namespace = Some(self.namespace.clone());
        object.metadata.labels = Some(BTreeMap::from([
            (LABEL_MANAGED_BY.to_owned(), MANAGED_BY_VALUE.to_owned()),
            (
                LABEL_PRIMITIVE.to_owned(),
                Seg::Cache.primitive_label().to_owned(),
            ),
        ]));
        object.metadata.annotations = Some(BTreeMap::from([(
            ANNOTATION_NAME.to_owned(),
            key.to_owned(),
        )]));
        Ok(object)
    }

    /// Rejects a value over the configured size cap **before** any request (§6.6).
    fn check_value_size(&self, value: &[u8]) -> Result<(), ClusterError> {
        if value.len() > self.max_value_bytes {
            return Err(ClusterError::InvalidConfig {
                reason: format!(
                    "cache value of {} bytes exceeds max_value_bytes ({}); this cache is not a \
                     blob store (DESIGN.md 6.6)",
                    value.len(),
                    self.max_value_bytes
                ),
            });
        }
        Ok(())
    }

    /// Notifies the sweeper of the deadline the API server acknowledged.
    fn arm_sweeper(&self, key: &str, applied: &ClusterCacheEntry) {
        let Some(tx) = &self.sweep_tx else { return };
        let deadline = applied.spec.expires_at.as_deref();
        let cmd = match deadline.and_then(|s| s.parse::<Timestamp>().ok()) {
            Some(at) => SweepCmd::Arm {
                key: key.to_owned(),
                at,
            },
            None => SweepCmd::Disarm {
                key: key.to_owned(),
            },
        };
        let _sent = tx.send(cmd);
    }
}

/// The native Kubernetes cache backend (§6).
pub struct K8sCache {
    runtime: Arc<CacheRuntime>,
    shutdown: CancellationToken,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    /// Flips to `true` once the shared watcher's initial list completes (its first
    /// `InitDone`), so the handle's `build_and_start` can return only after the
    /// watch cache is populated (DESIGN.md §3.2). Starts `true` when `cache_watch`
    /// is off — there is no watcher to wait for.
    ready_rx: tokio::sync::watch::Receiver<bool>,
}

impl K8sCache {
    /// Builds a cache backend from a resolved client and the cache config (§3.5),
    /// spawning the shared watcher and sweeper when `cache_watch` is enabled.
    ///
    /// # Errors
    ///
    /// [`ClusterError::InvalidConfig`] when `lease_prefix` is not a legal RFC 1123
    /// label (§2.2).
    pub fn new(resolved: &ResolvedClient, config: &K8sCacheConfig) -> Result<Self, ClusterError> {
        naming::validate_lease_prefix(&config.lease_prefix)?;
        let shutdown = CancellationToken::new();
        let registry = Arc::new(CacheRegistry::new());

        let (sweep_tx, sweep_rx) = if config.cache_watch {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let runtime = Arc::new(CacheRuntime {
            client: resolved.client.clone(),
            namespace: resolved.namespace.clone(),
            lease_prefix: config.lease_prefix.clone(),
            request_timeout: Duration::from_millis(config.request_timeout_ms),
            deadline_clock: DeadlineClock::new()?,
            read_mode: config.cache_reads,
            cache_watch: config.cache_watch,
            max_value_bytes: config.max_value_bytes,
            put_max_retries: config.put_max_retries,
            max_acquire_backoff: Duration::from_millis(config.max_acquire_backoff_ms),
            registry,
            cas_hints: Mutex::new(LruCache::sparse(
                NonZeroUsize::new(CAS_HINT_CAPACITY).unwrap_or(NonZeroUsize::MIN),
            )),
            sweep_tx,
        });

        // Ready immediately when there is no watcher to wait for; otherwise the
        // watcher flips this on its first `InitDone`.
        let (ready_tx, ready_rx) = tokio::sync::watch::channel(!config.cache_watch);

        let backend = Self {
            runtime,
            shutdown,
            tasks: Arc::new(Mutex::new(Vec::new())),
            ready_rx,
        };
        if config.cache_watch {
            backend.spawn_watcher(ready_tx);
            if let Some(rx) = sweep_rx {
                backend.spawn_sweeper(rx);
            }
        } else {
            // No watcher to arm the deadline heap, so reclamation runs on the
            // documented fixed-interval fallback instead (§6.2). `cache_sweep_interval_ms`
            // is rejected at zero in `build_and_start`, so this is always throttled.
            backend.spawn_interval_sweeper(Duration::from_millis(config.cache_sweep_interval_ms));
        }
        Ok(backend)
    }

    /// Resolves once the shared watcher's initial list has completed (§3.2), so a
    /// handle's `build_and_start` returns only after the watch cache is populated.
    /// Returns immediately when `cache_watch` is off, or if the watcher has already
    /// exited (its sender dropped) — a caller must not block startup on a watcher
    /// that is gone.
    pub async fn wait_ready(&self) {
        let mut rx = self.ready_rx.clone();
        if *rx.borrow() {
            return;
        }
        let _ready_or_sender_gone = rx.wait_for(|&ready| ready).await;
    }

    /// Cancels the shared tasks and awaits them (§11).
    pub async fn stop(&self) {
        // Deliver a terminal `Closed(Shutdown)` to every active watch *before* the
        // watcher task is torn down (§11 step 3): the watcher returns on `shutdown`
        // without notifying its subscribers, so this is the only place they learn
        // the plugin is going away rather than a silent end-of-stream.
        self.runtime
            .registry
            .broadcast_closed(&ClusterError::Shutdown);
        self.shutdown.cancel();
        let handles = {
            let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *tasks)
        };
        for handle in handles {
            let _joined = handle.await;
        }
    }

    fn track(&self, handle: JoinHandle<()>) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }

    /// Cancels the shared tasks synchronously, without awaiting them or delivering
    /// the terminal `Closed` — the teardown the handle's `Drop` uses when `stop()`
    /// was never called and cannot `.await` (§11).
    pub fn cancel(&self) {
        self.shutdown.cancel();
    }

    /// The label selector matching every managed cache object in the namespace.
    fn cache_selector() -> String {
        format!(
            "{LABEL_MANAGED_BY}={MANAGED_BY_VALUE},{LABEL_PRIMITIVE}={}",
            Seg::Cache.primitive_label()
        )
    }

    /// Creates `req` at version 1 and arms the sweeper. `Ok(false)` when the key
    /// already exists.
    async fn create_for_put(
        &self,
        api: &Api<ClusterCacheEntry>,
        req: &PutRequest<'_>,
    ) -> Result<bool, ClusterError> {
        let object = self.runtime.new_object(req.key, req.value, 1, req.ttl)?;
        let created = self
            .runtime
            .timed(
                "create cache entry",
                guarded::create(api, &object, CallSite::CachePut),
            )
            .await?;
        if let Created::Created(applied) = created {
            self.runtime.remember_cas_hint(req.key, &applied);
            self.runtime.arm_sweeper(req.key, &applied);
            return Ok(true);
        }
        Ok(false)
    }

    /// Spawns the single shared cache watcher feeding the registry and sweeper (§6.3).
    ///
    /// `ready_tx` is flipped to `true` on the first `InitDone` — the marker that the
    /// watcher's initial list is complete — so `wait_ready` (and through it a
    /// handle's `build_and_start`) can gate on a populated watch cache (§3.2).
    fn spawn_watcher(&self, ready_tx: tokio::sync::watch::Sender<bool>) {
        let runtime = Arc::clone(&self.runtime);
        let shutdown = self.shutdown.clone();
        let handle = tokio::spawn(async move {
            let api = runtime.api();
            let wc = watcher::Config::default().labels(&Self::cache_selector());
            let stream = watcher(api, wc);
            tokio::pin!(stream);
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    event = stream.next() => {
                        match event {
                            Some(Ok(event)) => {
                                // The initial list is complete at the first
                                // `InitDone`; flip readiness before dispatching it
                                // (a re-list's later `InitDone`s are harmless no-ops).
                                if matches!(event, watcher::Event::InitDone) {
                                    let _sent = ready_tx.send(true);
                                }
                                dispatch_watch_event(&runtime, &event);
                            }
                            // `kube`'s watcher retries and re-lists internally (a
                            // relist surfaces to subscribers as `Reset`), so an error
                            // item here is transient — but log it so a *persistent*
                            // failure (e.g. RBAC revoked mid-flight) is diagnosable
                            // rather than silently starving the watch cache.
                            Some(Err(err)) => tracing::warn!(
                                error = %err,
                                "cluster.provider.cache_watch_error: the cache watcher stream \
                                 returned an error; kube retries internally"
                            ),
                            // End of stream: no further cache watch events will ever be
                            // delivered in this process. Unlike the `Err` arm above, kube
                            // does not retry this, so make the failure visible — an ERROR
                            // log plus a terminal `Closed` to every subscriber — rather
                            // than returning silently and leaving every watch hanging with
                            // nothing in the logs. `ConnectionLost` (retryable) rather than
                            // `Shutdown`, so a consumer that wrapped the watch in the SDK's
                            // `auto_restart` can reconnect (§6.3).
                            None => {
                                tracing::error!(
                                    "cluster.provider.cache_watch_ended: the shared cache watcher \
                                     stream ended; no further cache watch events will be delivered \
                                     in this process"
                                );
                                runtime.registry.broadcast_closed(&ClusterError::Provider {
                                    kind: cluster_sdk::ProviderErrorKind::ConnectionLost,
                                    message: "the shared cache watcher stream ended".to_owned(),
                                });
                                return;
                            }
                        }
                    }
                }
            }
        });
        self.track(handle);
    }

    /// Spawns the deadline-armed sweeper task (§6.2).
    fn spawn_sweeper(&self, rx: mpsc::UnboundedReceiver<SweepCmd>) {
        let handle = tokio::spawn(sweeper::run_sweeper(
            Arc::clone(&self.runtime),
            rx,
            self.shutdown.clone(),
        ));
        self.track(handle);
    }

    /// Spawns the fixed-interval sweeper used when `cache_watch: false` (§6.2), the
    /// fallback for the mode that has no shared watcher to arm the deadline heap.
    fn spawn_interval_sweeper(&self, interval: Duration) {
        let handle = tokio::spawn(sweeper::run_interval_sweeper(
            Arc::clone(&self.runtime),
            Self::cache_selector(),
            interval,
            self.shutdown.clone(),
        ));
        self.track(handle);
    }
}

/// Applies one watcher event to the registry and the sweeper (§6.3).
fn dispatch_watch_event(runtime: &CacheRuntime, event: &watcher::Event<ClusterCacheEntry>) {
    use watcher::Event;
    let applied = match event {
        Event::Apply(entry) | Event::InitApply(entry) => Some(entry),
        _ => None,
    };
    let object = match event {
        Event::Delete(entry) => Some(entry),
        _ => applied,
    };
    if object.is_some_and(|entry| runtime.owned_key(entry).is_none()) {
        return;
    }
    match watch::classify_event(event) {
        watch::CacheSignal::Event(cache_event) => runtime.registry.dispatch(&cache_event, applied),
        watch::CacheSignal::Relisted => runtime.registry.broadcast_reset(),
        watch::CacheSignal::Quiet => {}
    }
    let sweep = applied.and_then(|entry| key_of(entry).map(|key| (key, &entry.spec.expires_at)));
    if let (Some(tx), Some((key, expires_at))) = (&runtime.sweep_tx, sweep) {
        let cmd = match expires_at
            .as_deref()
            .and_then(|s| s.parse::<Timestamp>().ok())
        {
            Some(at) => SweepCmd::Arm { key, at },
            None => SweepCmd::Disarm { key },
        };
        let _sent = tx.send(cmd);
    }
}

#[async_trait]
impl ClusterCacheBackend for K8sCache {
    /// Declares the read consistency the caller may rely on (§6.5). `Quorum` is
    /// linearizable; `Cached` is declared eventually consistent.
    ///
    /// Note: `read_mode` currently governs only this *declaration*. Every read still
    /// issues an API-server GET/LIST (a quorum read), so `Cached` returns a result at
    /// least as fresh as the eventually-consistent contract promises — never weaker.
    /// Serving `Cached` from the watch cache (`resourceVersion=0`) to shed quorum-read
    /// cost is a future optimization on the request path, not a change to this
    /// declaration.
    fn consistency(&self) -> CacheConsistency {
        match self.runtime.read_mode {
            ReadMode::Quorum => CacheConsistency::Linearizable,
            ReadMode::Cached => CacheConsistency::EventuallyConsistent,
        }
    }

    /// Native watch capability, honest about the operator mode. With the shared
    /// watcher running, exact watch and native prefix watch are both served (§6.3).
    /// With `cache_watch: false` no task feeds the registry, so neither is — and this
    /// must declare `without_watch()` (not `new(false)`, which still asserts exact
    /// watch): the SDK gates `CacheCapability::Watch`/`PrefixWatch` on it, and
    /// `CasBasedLeaderElectionBackend::elect` reads `features().watch` before degrading
    /// to its renewal timer. A backend that cannot watch one key cannot watch a family
    /// either (same idiom as the redis plugin's `watch_mode: disabled`).
    fn features(&self) -> CacheFeatures {
        if self.runtime.cache_watch {
            CacheFeatures::new(true)
        } else {
            CacheFeatures::without_watch()
        }
    }

    fn provider_name(&self) -> &'static str {
        crate::provider::PROVIDER_NAME
    }

    async fn get(&self, key: &str) -> Result<Option<CacheEntry>, ClusterError> {
        match self.runtime.read_live(key).await? {
            Some(entry) => {
                self.runtime.remember_cas_hint(key, &entry);
                Ok(Some(entry.spec.to_cache_entry()?))
            }
            None => Ok(None),
        }
    }

    async fn contains(&self, key: &str) -> Result<bool, ClusterError> {
        Ok(self.runtime.read_live(key).await?.is_some())
    }

    async fn put(&self, req: PutRequest<'_>) -> Result<(), ClusterError> {
        self.runtime.check_value_size(req.value)?;
        let api = self.runtime.api();
        let name = self.runtime.object_name(req.key);

        // Bounded create-then-overwrite (§6.1): create at v1, else read + guarded
        // replace at prev+1, retrying a lost race within the budget.
        if self.create_for_put(&api, &req).await? {
            return Ok(());
        }

        for _attempt in 0..=self.runtime.put_max_retries {
            let Some(mut current) = self.runtime.read_raw(req.key).await? else {
                // Vanished between create and read (a concurrent delete/sweep):
                // create again at v1 rather than spinning the budget on re-reads.
                if self.create_for_put(&api, &req).await? {
                    return Ok(());
                }
                // Recreated by someone else in the meantime: re-read + guarded replace.
                continue;
            };
            if current.metadata.deletion_timestamp.is_some() {
                self.runtime.backoff().await;
                continue;
            }
            let version = next_version(u64::try_from(current.spec.version).unwrap_or(0));
            current.spec = ClusterCacheEntrySpec::new(
                req.value,
                version,
                expiry_deadline(req.ttl, Timestamp::now())?,
            );
            clear_prepared_cas(&mut current);
            let replaced = self
                .runtime
                .timed(
                    "put cache entry",
                    guarded::replace(&api, &name, &current, CallSite::CachePut),
                )
                .await?;
            match replaced {
                Replaced::Applied(applied) => {
                    self.runtime.remember_cas_hint(req.key, &applied);
                    self.runtime.arm_sweeper(req.key, &applied);
                    return Ok(());
                }
                // Deleted between the read and the PUT: create again at v1 (§6.1).
                Replaced::Gone => {
                    if self.create_for_put(&api, &req).await? {
                        return Ok(());
                    }
                    // Recreated by someone else in the meantime: re-read + replace.
                }
                // A 409: someone else wrote; re-read and retry within the budget,
                // after a jittered backoff so concurrent writers do not spin in
                // lock-step (§6.1).
                Replaced::Conflict => self.runtime.backoff().await,
            }
        }
        Err(ClusterError::Provider {
            kind: cluster_sdk::ProviderErrorKind::ResourceExhausted,
            message: format!(
                "put lost {} races on key `{}`",
                self.runtime.put_max_retries, req.key
            ),
        })
    }

    async fn put_if_absent(&self, req: PutRequest<'_>) -> Result<Option<CacheEntry>, ClusterError> {
        self.runtime.check_value_size(req.value)?;
        let api = self.runtime.api();

        // A 409 may come from an expired object that still occupies the name.
        // Reclaim it with a guarded delete and re-create, as on the read path
        // (§6.2). Only a live entry yields `Ok(None)`.
        // `.max(1)`: the reclaim path needs two rounds — one to delete the expired
        // object, one to re-create — so a `put_max_retries` of 0 (a coherent "no
        // contention retries" setting) must still allow the single reclaim+recreate to
        // complete rather than returning `ResourceExhausted` after deleting but before
        // recreating.
        for attempt in 0..=u32::from(self.runtime.put_max_retries).max(1) {
            let object = self.runtime.new_object(req.key, req.value, 1, req.ttl)?;
            let created = self
                .runtime
                .timed(
                    "put_if_absent cache entry",
                    guarded::create(&api, &object, CallSite::PutIfAbsent),
                )
                .await?;
            if let Created::Created(applied) = created {
                return self.runtime.record_cache_write(req.key, &applied).map(Some);
            }
            // `Created::Exists`: something occupies the name. Re-read to decide whether
            // it is live (present) or expired (logically absent).
            let Some(current) = self.runtime.read_raw(req.key).await? else {
                continue; // vanished between the create and the read: re-create
            };
            if current.metadata.deletion_timestamp.is_some() {
                self.runtime.backoff().await;
                continue;
            }
            if !is_expired(current.spec.expires_at.as_deref(), Timestamp::now()) {
                return Ok(None); // genuinely present
            }
            // Expired: reclaim it. A `404`/`409` comes back as `Ok(false)` — a
            // concurrent sweeper or a rival successor got there first — and either way
            // the next iteration's create re-decides against the live state.
            tracing::debug!(
                key = %req.key, attempt,
                "cluster.provider.cache_put_if_absent_reclaim: reclaiming an expired entry before \
                 re-creating"
            );
            let _reclaimed = self.runtime.fence_expiry(&current).await?;
            // Jittered backoff so N racing successors (a CAS leader-election failover)
            // do not retry the reclaim in lock-step and amplify load on the hot key.
            self.runtime.backoff().await;
        }
        Err(ClusterError::Provider {
            kind: cluster_sdk::ProviderErrorKind::ResourceExhausted,
            message: format!(
                "put_if_absent lost {} reclaim races on key `{}`",
                self.runtime.put_max_retries, req.key
            ),
        })
    }

    async fn delete(&self, key: &str) -> Result<bool, ClusterError> {
        let api = self.runtime.api();
        let name = self.runtime.object_name(key);
        // Unconditional delete; 404 → false (§6.1). Bounded by `request_timeout`
        // like every other request path, so a stalled API server can't hang the caller.
        self.runtime
            .timed("delete cache entry", async {
                match api.delete(&name, &kube::api::DeleteParams::default()).await {
                    Ok(_) => Ok(true),
                    Err(kube::Error::Api(status)) if status.code == 404 => Ok(false),
                    Err(err) => Err(k8s_error::map_kube_error(&err)),
                }
            })
            .await
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        expected_version: u64,
        new_value: &[u8],
        ttl: Ttl,
    ) -> Result<CacheEntry, ClusterError> {
        self.runtime.check_value_size(new_value)?;
        let Some(current) = self.runtime.read_live(key).await? else {
            // Absent (or expired): the expected version cannot match.
            return Err(ClusterError::CasConflict {
                key: key.to_owned(),
                current: None,
            });
        };
        let current_version = u64::try_from(current.spec.version).unwrap_or(0);
        if current_version != expected_version {
            // Mismatch on the read: the live entry is in hand, no write (§6.1).
            return Err(ClusterError::CasConflict {
                key: key.to_owned(),
                current: Some(current.spec.to_cache_entry()?),
            });
        }
        match self
            .runtime
            .replace_cas(key, current, new_value, ttl)
            .await?
        {
            Replaced::Applied(applied) => self.runtime.record_cache_write(key, &applied),
            // Matched at the read but lost the guarded write to another writer or a
            // delete: re-read once to carry the live entry in the conflict (§6.1).
            Replaced::Conflict | Replaced::Gone => {
                let current = match self.runtime.read_live(key).await? {
                    Some(entry) => Some(entry.spec.to_cache_entry()?),
                    None => None,
                };
                Err(ClusterError::CasConflict {
                    key: key.to_owned(),
                    current,
                })
            }
        }
    }

    async fn compare_and_swap_value(
        &self,
        key: &str,
        expected_value: &[u8],
        new_value: &[u8],
        ttl: Ttl,
    ) -> Result<CacheEntry, ClusterError> {
        self.runtime.check_value_size(new_value)?;
        // A hint is never evidence for a mismatch or for absence. A stale matching
        // hint can only incur a failed guarded write and an authoritative read.
        if let Some(hint) = self.runtime.matching_cas_hint(key, expected_value)
            && let Replaced::Applied(applied) =
                self.runtime.replace_cas(key, hint, new_value, ttl).await?
        {
            return self.runtime.record_cache_write(key, &applied);
        }

        let Some(current) = self.runtime.read_live(key).await? else {
            return Err(ClusterError::CasConflict {
                key: key.to_owned(),
                current: None,
            });
        };
        let current_entry = current.spec.to_cache_entry()?;
        if current_entry.value.as_slice() != expected_value {
            self.runtime.remember_cas_hint(key, &current);
            return Err(ClusterError::CasConflict {
                key: key.to_owned(),
                current: Some(current_entry),
            });
        }
        match self
            .runtime
            .replace_cas(key, current, new_value, ttl)
            .await?
        {
            Replaced::Applied(applied) => self.runtime.record_cache_write(key, &applied),
            Replaced::Conflict | Replaced::Gone => Err(ClusterError::CasConflict {
                key: key.to_owned(),
                current: self.get(key).await?,
            }),
        }
    }

    fn deadline_clock_trusted(&self) -> bool {
        self.runtime.deadline_clock.trusted()
    }

    async fn compare_and_swap_value_before(
        &self,
        key: &str,
        expected_value: &[u8],
        new_value: &[u8],
        ttl: Ttl,
        deadline_unix_ms: u64,
    ) -> Result<CacheEntry, ClusterError> {
        self.runtime.check_value_size(new_value)?;
        let deadline = deadline_unix_ms.saturating_sub(LEASE_CLOCK_MARGIN_MS);
        let deadline = i64::try_from(deadline)
            .ok()
            .and_then(|ms| Timestamp::from_millisecond(ms).ok())
            .ok_or_else(|| ClusterError::InvalidConfig {
                reason: "cache CAS cutoff cannot be represented as a timestamp".to_owned(),
            })?;
        self.runtime
            .timed(
                "deadline-guarded cache value CAS",
                self.runtime
                    .cas_before(key, expected_value, new_value, ttl, deadline),
            )
            .await
    }

    async fn compare_and_delete(
        &self,
        key: &str,
        expected_value: &[u8],
    ) -> Result<bool, ClusterError> {
        // Override the SDK's best-effort get-then-delete with an atomic guarded
        // delete: get, and if the value matches, delete on rV+uid (§6.1).
        let Some(current) = self.runtime.read_live(key).await? else {
            return Ok(false);
        };
        if current.spec.to_cache_entry()?.value.as_slice() != expected_value {
            return Ok(false);
        }
        let api = self.runtime.api();
        let name = self.runtime.object_name(key);
        self.runtime
            .timed(
                "compare_and_delete cache entry",
                guarded::delete(&api, &name, &current.metadata),
            )
            .await
    }

    async fn watch(&self, key: &str) -> Result<CacheWatch, ClusterError> {
        // Canonical feature string: `CasBasedLeaderElectionBackend::elect` matches
        // `Unsupported { feature: "watch" }` exactly to degrade to its renewal timer;
        // any other string propagates and kills the election (§6.3, cluster #4778).
        if !self.runtime.cache_watch {
            return Err(ClusterError::Unsupported { feature: "watch" });
        }
        let (sender, watch) = CacheWatch::channel(WATCH_BUFFER);
        self.runtime.registry.subscribe_key(key, sender);
        Ok(watch)
    }

    async fn watch_prefix(&self, prefix: &str) -> Result<CacheWatch, ClusterError> {
        if !self.runtime.cache_watch {
            return Err(ClusterError::Unsupported {
                feature: "prefix_watch",
            });
        }
        let (sender, watch) = CacheWatch::channel(WATCH_BUFFER);
        self.runtime.registry.subscribe_prefix(prefix, None, sender);
        Ok(watch)
    }

    async fn watch_prefix_with_values(
        &self,
        prefix: &str,
        value_prefix: &str,
    ) -> Result<CacheWatch, ClusterError> {
        if !self.runtime.cache_watch {
            return Err(ClusterError::Unsupported {
                feature: "watch_prefix_with_values",
            });
        }
        let (sender, watch) = CacheWatch::channel(WATCH_BUFFER);
        self.runtime
            .registry
            .subscribe_prefix(prefix, Some(value_prefix), sender);
        Ok(watch)
    }

    async fn scan_prefix(&self, prefix: &str) -> Result<Vec<String>, ClusterError> {
        let selector = Self::cache_selector();
        for _attempt in 0..=u32::from(self.runtime.put_max_retries).max(1) {
            if let Some(keys) = scan::scan_live_prefix(&self.runtime, &selector, prefix).await? {
                return Ok(keys);
            }
        }
        Err(ClusterError::Provider {
            kind: cluster_sdk::ProviderErrorKind::ResourceExhausted,
            message: format!("could not fence expiry while scanning cache prefix `{prefix}`"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{expiry_deadline, is_expired, next_version};
    use cluster_sdk::cache::Ttl;
    use k8s_openapi::jiff::{SignedDuration, Timestamp};
    use std::time::Duration;

    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_second(secs).unwrap()
    }

    #[test]
    fn read_path_expiry_is_authoritative() {
        let now = ts(1_000);
        // Indefinite never expires.
        assert!(!is_expired(None, now));
        // A deadline in the past → expired (reads as absent).
        let past = (now - SignedDuration::from_secs(1)).to_string();
        assert!(is_expired(Some(&past), now));
        // Exactly now → expired (deadline reached).
        assert!(is_expired(Some(&now.to_string()), now));
        // A future deadline → live.
        let future = (now + SignedDuration::from_secs(1)).to_string();
        assert!(!is_expired(Some(&future), now));
        // A malformed deadline is not silently treated as expired.
        assert!(!is_expired(Some("not-a-timestamp"), now));
    }

    #[test]
    fn version_strictly_increases_and_saturates() {
        assert_eq!(next_version(0), 1);
        assert_eq!(next_version(1), 2);
        assert_eq!(next_version(41), 42);
        assert_eq!(next_version(u64::MAX), u64::MAX); // saturates, never wraps
    }

    #[test]
    fn expiry_deadline_is_now_plus_ttl_or_absent() {
        let now = ts(1_000);
        assert_eq!(expiry_deadline(Ttl::Indefinite, now).unwrap(), None);
        let at = expiry_deadline(Ttl::Of(Duration::from_secs(50)), now)
            .unwrap()
            .unwrap();
        assert_eq!(at.parse::<Timestamp>().unwrap(), ts(1_050));
        // Sub-second TTLs are representable exactly (§2.9) — 50ms lands off a whole
        // second, unlike the Lease's integer-seconds field.
        let ms = expiry_deadline(Ttl::Of(Duration::from_millis(50)), now)
            .unwrap()
            .unwrap();
        assert!(ms.parse::<Timestamp>().unwrap() > now);
    }

    #[test]
    fn expiry_deadline_errors_on_an_unrepresentable_ttl() {
        // A TTL that overflows the absolute-timestamp range is a hard error naming the
        // TTL, not a silent collapse to `now` that would read as already expired.
        let now = ts(1_000);
        let err = expiry_deadline(Ttl::Of(Duration::MAX), now).unwrap_err();
        match err {
            cluster_sdk::ClusterError::InvalidConfig { reason } => {
                assert!(reason.contains("cannot be represented"), "reason: {reason}");
            }
            other => panic!("expected InvalidConfig, got {other:?}"),
        }
    }
}

/// A key deleted between the read and the guarded `PUT`, replayed against a
/// scripted API server so the `404` path is tested deterministically.
#[cfg(test)]
mod vanished_object_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]

    use super::K8sCache;
    use crate::client::ResolvedClient;
    use crate::config::K8sCacheConfig;
    use crate::test_support::{Reply, object_not_found, scripted_client, status_body};
    use cluster_sdk::ClusterError;
    use cluster_sdk::cache::{ClusterCacheBackend, PutRequest, Ttl};
    use http::{Method, Request, Response};
    use kube::client::Body;
    use serde_json::{Value, json};
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{Notify, oneshot};

    const GROUP: &str = "cluster.cf-gears.io";
    const PLURAL: &str = "clustercacheentries";

    /// A cache over `script`, with no watcher and a sweeper that never runs.
    fn cache(script: Vec<Reply>) -> (K8sCache, crate::test_support::Seen) {
        let (client, seen) = scripted_client(script);
        (cache_with_client(client), seen)
    }

    fn cache_with_client(client: kube::Client) -> K8sCache {
        let resolved = ResolvedClient {
            client,
            namespace: "ns".to_owned(),
            identity: "test".to_owned(),
        };
        let config = K8sCacheConfig {
            max_acquire_backoff_ms: 1,
            cache_watch: false,
            cache_sweep_interval_ms: 3_600_000,
            ..K8sCacheConfig::default()
        };
        K8sCache::new(&resolved, &config).expect("cache")
    }

    /// A stored `ClusterCacheEntry` named `name` at `spec.version`.
    fn entry(name: &str, version: i64) -> Value {
        json!({
            "apiVersion": format!("{GROUP}/v1"),
            "kind": "ClusterCacheEntry",
            "metadata": {
                "name": name, "namespace": "ns",
                "resourceVersion": "100", "uid": "uid-1",
            },
            "spec": { "value": "b2xk", "version": version },
        })
    }

    fn methods(seen: &crate::test_support::Seen) -> Vec<Method> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect()
    }

    fn labeled_entry(lease_prefix: &str, key: &str, expired: bool) -> Value {
        let name = crate::naming::lease_name(lease_prefix, crate::naming::Seg::Cache, key);
        let mut object = entry(&name, 1);
        object["metadata"]["annotations"] = json!({ (super::ANNOTATION_NAME): key });
        if expired {
            object["spec"]["expiresAt"] = json!("2000-01-01T00:00:00Z");
        }
        object
    }

    fn list_response(items: &[Value]) -> Value {
        json!({
            "apiVersion": format!("{GROUP}/v1"),
            "kind": "ClusterCacheEntryList",
            "metadata": {"resourceVersion": "100"},
            "items": items,
        })
    }

    #[tokio::test]
    async fn cache_watch_ignores_objects_from_another_prefix() {
        use cluster_sdk::cache::{CacheWatch, CacheWatchEvent};
        use kube::runtime::watcher::Event;

        let (cache, _) = cache(Vec::new());
        let (sender, mut watch) = CacheWatch::channel(8);
        cache
            .runtime
            .registry
            .subscribe_prefix("leases/", Some("leases/"), sender);
        let foreign: super::ClusterCacheEntry =
            serde_json::from_value(labeled_entry("other", "leases/item", false)).unwrap();
        super::dispatch_watch_event(&cache.runtime, &Event::InitApply(foreign.clone()));
        super::dispatch_watch_event(&cache.runtime, &Event::Apply(foreign.clone()));
        super::dispatch_watch_event(&cache.runtime, &Event::Delete(foreign));

        let local = serde_json::from_value(labeled_entry("cluster", "leases/item", false)).unwrap();
        super::dispatch_watch_event(&cache.runtime, &Event::Apply(local));
        let event = tokio::time::timeout(Duration::from_secs(1), watch.recv())
            .await
            .unwrap();
        assert!(matches!(
            event,
            Some(CacheWatchEvent::ChangedWithValue { key, entry })
                if key == "leases/item" && entry.value == b"old"
        ));
        assert!(
            tokio::time::timeout(Duration::ZERO, watch.recv())
                .await
                .is_err()
        );
        cache.stop().await;
    }

    #[tokio::test]
    async fn cache_scan_and_sweep_ignore_objects_from_another_prefix() {
        let local_expired = labeled_entry("cluster", "leases/expired", true);
        let listing = list_response(&[
            labeled_entry("other", "leases/foreign-live", false),
            labeled_entry("other", "leases/foreign-expired", true),
            labeled_entry("cluster", "leases/live", false),
            local_expired.clone(),
        ]);
        let (cache, seen) = cache(vec![
            (Method::GET, 200, listing.clone()),
            (Method::DELETE, 200, local_expired.clone()),
            (Method::GET, 200, listing),
            (Method::DELETE, 200, local_expired.clone()),
        ]);

        assert_eq!(cache.scan_prefix("leases/").await.unwrap(), ["leases/live"]);
        super::sweeper::interval_sweep_pass(
            &cache.runtime,
            &K8sCache::cache_selector(),
            &cache.shutdown,
        )
        .await
        .expect("sweep local objects");
        assert_eq!(
            methods(&seen),
            [Method::GET, Method::DELETE, Method::GET, Method::DELETE]
        );
        let name = local_expired["metadata"]["name"].as_str().unwrap();
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|(method, path)| { *method != Method::DELETE || path.ends_with(name) })
        );
        cache.stop().await;
    }

    /// `put` creates the key again when the guarded `PUT` gets a `404`.
    #[tokio::test]
    async fn put_recreates_when_the_object_vanishes_before_the_guarded_replace() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let (cache, seen) = cache(vec![
            (
                Method::POST,
                409,
                status_body(409, "AlreadyExists", "already exists"),
            ),
            (Method::GET, 200, entry(&name, 4)),
            (Method::PUT, 404, object_not_found(GROUP, PLURAL, &name)),
            (Method::POST, 201, entry(&name, 1)),
        ]);
        let res = cache
            .put(PutRequest {
                key: "k",
                value: b"new",
                ttl: Ttl::Indefinite,
            })
            .await;
        assert!(
            res.is_ok(),
            "put must upsert across a concurrent delete: {res:?}"
        );
        assert_eq!(
            methods(&seen),
            [Method::POST, Method::GET, Method::PUT, Method::POST],
            "the vanished object is re-created directly, with no extra read"
        );
        cache.stop().await;
    }

    /// `compare_and_swap` returns `CasConflict { current: None }` when the guarded
    /// `PUT` gets a `404`.
    #[tokio::test]
    async fn cas_on_an_object_deleted_after_the_read_is_a_conflict_with_no_current() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let (cache, seen) = cache(vec![
            (Method::GET, 200, entry(&name, 4)),
            (Method::PUT, 404, object_not_found(GROUP, PLURAL, &name)),
            (Method::GET, 404, object_not_found(GROUP, PLURAL, &name)),
        ]);
        let res = cache
            .compare_and_swap("k", 4, b"new", Ttl::Indefinite)
            .await;
        match res {
            Err(ClusterError::CasConflict { current, .. }) => assert!(current.is_none()),
            other => panic!("expected CasConflict {{ current: None }}, got {other:?}"),
        }
        assert_eq!(methods(&seen), [Method::GET, Method::PUT, Method::GET]);
        cache.stop().await;
    }

    #[tokio::test]
    async fn warm_lease_renewals_send_one_put_each_and_no_gets() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let ttl = Ttl::Of(std::time::Duration::from_secs(60));
        let deadline = super::expiry_deadline(ttl, super::Timestamp::now()).unwrap();
        let mut created = entry(&name, 1);
        created["spec"]["expiresAt"] = json!(deadline);
        let mut renewed = created.clone();
        renewed["metadata"]["resourceVersion"] = json!("101");
        renewed["spec"]["value"] = json!("bmV3");
        renewed["spec"]["version"] = json!(2);
        let mut renewed_again = renewed.clone();
        renewed_again["metadata"]["resourceVersion"] = json!("102");
        renewed_again["spec"]["value"] = json!("bmV4dA==");
        renewed_again["spec"]["version"] = json!(3);
        let (cache, seen) = cache(vec![
            (Method::POST, 201, created),
            (Method::PUT, 200, renewed),
            (Method::PUT, 200, renewed_again),
        ]);
        let initial = cache
            .put_if_absent(PutRequest {
                key: "k",
                value: b"old",
                ttl,
            })
            .await
            .unwrap()
            .unwrap();
        let updated = cache
            .compare_and_swap_value("k", &initial.value, b"new", ttl)
            .await
            .unwrap();
        let latest = cache
            .compare_and_swap_value("k", &updated.value, b"next", ttl)
            .await
            .unwrap();
        assert_eq!(latest.version, 3);
        assert_eq!(latest.value, b"next");
        assert_eq!(methods(&seen), [Method::POST, Method::PUT, Method::PUT]);
        cache.stop().await;
    }

    #[tokio::test]
    async fn stale_value_cas_hint_cannot_overwrite_a_recreated_entry() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let mut successor = entry(&name, 1);
        successor["metadata"]["resourceVersion"] = json!("101");
        successor["metadata"]["uid"] = json!("uid-2");
        successor["spec"]["value"] = json!("bmV3");
        let (cache, seen) = cache(vec![
            (Method::GET, 200, entry(&name, 1)),
            (
                Method::PUT,
                409,
                status_body(409, "Conflict", "resource version differs"),
            ),
            (Method::GET, 200, successor),
        ]);
        let original = cache.get("k").await.unwrap().unwrap();
        let err = cache
            .compare_and_swap_value("k", &original.value, b"stale", Ttl::Indefinite)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClusterError::CasConflict { current: Some(current), .. }
            if current.value == b"new" && current.version == 1)
        );
        assert_eq!(methods(&seen), [Method::GET, Method::PUT, Method::GET]);
        cache.stop().await;
    }

    #[tokio::test]
    async fn value_cas_refuses_expired_objects_without_waiting_for_the_sweeper() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let mut expired = entry(&name, 1);
        expired["spec"]["expiresAt"] = json!("1970-01-01T00:00:00Z");
        let (cache, seen) = cache(vec![
            (Method::GET, 200, expired.clone()),
            (Method::DELETE, 200, expired.clone()),
        ]);
        let hint = serde_json::from_value(expired).unwrap();
        cache.runtime.remember_cas_hint("k", &hint);
        assert!(matches!(
            cache
                .runtime
                .replace_cas("k", hint, b"new", Ttl::Indefinite)
                .await,
            Ok(super::Replaced::Conflict)
        ));
        let err = cache
            .compare_and_swap_value("k", b"old", b"new", Ttl::Indefinite)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ClusterError::CasConflict { current: None, .. }
        ));
        assert_eq!(methods(&seen), [Method::GET, Method::DELETE]);
        cache.stop().await;
    }

    async fn request_json(req: Request<Body>) -> Value {
        serde_json::from_slice(&req.into_body().collect_bytes().await.unwrap()).unwrap()
    }

    fn commit_delayed_put(stored: &Mutex<Option<Value>>, mut write: Value) -> (u16, Value) {
        let mut stored = stored.lock().unwrap();
        if stored.as_ref().is_some_and(|entry| {
            entry["metadata"]["resourceVersion"] == write["metadata"]["resourceVersion"]
        }) {
            write["metadata"]["resourceVersion"] = json!("101");
            *stored = Some(write.clone());
            (200, write)
        } else {
            (
                409,
                status_body(409, "Conflict", "resource version differs"),
            )
        }
    }

    async fn wait_for_expiry(deadline: super::Timestamp) {
        loop {
            let now = super::Timestamp::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep(deadline.duration_since(now).unsigned_abs()).await;
        }
    }

    async fn delayed_generic_cas(fence_expiry_with_reader: bool) {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let deadline = super::Timestamp::now() + super::SignedDuration::from_secs(1);
        let mut original = entry(&name, 1);
        original["spec"]["expiresAt"] = json!(deadline.to_string());
        let stored = Arc::new(Mutex::new(Some(original)));
        let dispatched = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let committed = Arc::new(Notify::new());
        let server = tower::service_fn({
            let stored = Arc::clone(&stored);
            let name = name.clone();
            let dispatched = Arc::clone(&dispatched);
            let release = Arc::clone(&release);
            let committed = Arc::clone(&committed);
            move |req: Request<Body>| {
                let (stored, name, dispatched, release, committed) = (
                    Arc::clone(&stored),
                    name.clone(),
                    Arc::clone(&dispatched),
                    Arc::clone(&release),
                    Arc::clone(&committed),
                );
                async move {
                    let method = req.method().clone();
                    let not_found = || (404, object_not_found(GROUP, PLURAL, &name));
                    let (status, body) = match method {
                        Method::GET => stored
                            .lock()
                            .unwrap()
                            .clone()
                            .map_or_else(not_found, |entry| (200, entry)),
                        Method::DELETE => {
                            let body = request_json(req).await;
                            assert_eq!(
                                body["preconditions"],
                                json!({ "resourceVersion": "100", "uid": "uid-1" })
                            );
                            (200, stored.lock().unwrap().take().unwrap())
                        }
                        Method::PUT => {
                            let write = request_json(req).await;
                            assert_eq!(write["metadata"]["resourceVersion"], "100");
                            let (tx, rx) = oneshot::channel();
                            // Kubernetes may finish an in-flight write after the client
                            // drops its response. Model that work in a detached task.
                            tokio::spawn(async move {
                                dispatched.notify_one();
                                release.notified().await;
                                let _sent = tx.send(commit_delayed_put(&stored, write));
                                committed.notify_one();
                            });
                            rx.await.unwrap()
                        }
                        _ => panic!("unexpected request: {method}"),
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                }
            }
        });
        let cache = Arc::new(cache_with_client(kube::Client::new(server, "ns")));
        assert!(cache.get("k").await.unwrap().is_some());
        let renewal = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move {
                cache
                    .compare_and_swap_value("k", b"old", b"renewed", Ttl::Indefinite)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), dispatched.notified())
            .await
            .unwrap();
        wait_for_expiry(deadline).await;
        if fence_expiry_with_reader {
            assert!(cache.get("k").await.unwrap().is_none());
        } else {
            // Inspect the fake server without a cache read or sweep, which
            // would otherwise attempt to fence the expired resource version.
            let entry = stored.lock().unwrap();
            assert_eq!(
                entry.as_ref().unwrap()["metadata"]["resourceVersion"],
                "100"
            );
        }
        assert!(matches!(
            renewal.await.unwrap(),
            Err(ClusterError::Provider {
                kind: cluster_sdk::ProviderErrorKind::Timeout,
                ..
            })
        ));
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), committed.notified())
            .await
            .unwrap();
        let current = cache.get("k").await.unwrap();
        if fence_expiry_with_reader {
            assert!(stored.lock().unwrap().is_none());
            assert!(current.is_none());
        } else {
            let committed = current.unwrap();
            assert_eq!(committed.version, 2);
            assert_eq!(committed.value, b"renewed");
        }
        cache.stop().await;
    }

    #[tokio::test]
    async fn expired_reader_fences_a_delayed_renewal_even_if_the_client_times_out() {
        delayed_generic_cas(true).await;
    }

    #[tokio::test]
    async fn timed_out_value_cas_can_commit_after_expiry_without_a_fence() {
        delayed_generic_cas(false).await;
    }

    #[test]
    fn startup_clock_retries_uncertain_samples_and_reports_failure() {
        let mut attempts = 0;
        let clock = super::DeadlineClock::initialize(|| {
            attempts += 1;
            let mut sample = super::ClockSample::now();
            sample.after = if attempts == 1 {
                sample.before + super::MAX_CLOCK_DRIFT
            } else {
                sample.before
            };
            sample
        });
        assert!(clock.is_ok());
        assert_eq!(attempts, 2);

        let mut attempts = 0;
        let result = super::DeadlineClock::initialize(|| {
            attempts += 1;
            let mut sample = super::ClockSample::now();
            sample.after = sample.before + super::MAX_CLOCK_DRIFT;
            sample
        });
        assert!(matches!(result, Err(ClusterError::Provider { message, .. })
            if message.contains("could not sample the Kubernetes deadline clock")));
        assert_eq!(attempts, super::CLOCK_STARTUP_ATTEMPTS);
    }

    #[test]
    fn clock_check_uses_monotonic_intervals_and_latches_steps_in_both_directions() {
        for step in [-4, 4] {
            let clock = super::DeadlineClock::new().unwrap();
            let start_wall = clock.startup.wall;
            let check_time = clock.startup.after + Duration::from_secs(10);
            let aligned = super::ClockSample {
                before: check_time,
                wall: start_wall + super::SignedDuration::from_secs(10),
                after: check_time,
            };
            let interrupted = super::ClockSample {
                after: check_time + super::MAX_CLOCK_DRIFT,
                ..aligned
            };
            assert!(!clock.check(&interrupted));
            assert!(clock.check(&aligned));
            let stepped = super::ClockSample {
                wall: aligned.wall + super::SignedDuration::from_secs(step),
                ..aligned
            };
            assert!(!clock.check(&stepped));
            assert!(!clock.check(&aligned));
        }
    }

    fn detect_clock_step(cache: &K8sCache) {
        let clock = &cache.runtime.deadline_clock;
        let mut sample = super::ClockSample::now();
        sample.wall += super::SignedDuration::from_secs(4);
        assert!(!clock.check(&sample));
        assert!(!cache.deadline_clock_trusted());
    }

    #[tokio::test]
    async fn clock_loss_prevents_prepare_and_physical_expiry_fence() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let mut old = entry(&name, 1);
        expired(&mut old);
        let (cache, seen) = cache(vec![(Method::GET, 200, old)]);
        detect_clock_step(&cache);
        assert!(matches!(
            cache
                .compare_and_swap_value_before(
                    "k",
                    b"old",
                    b"new",
                    Ttl::Indefinite,
                    2_000_000_000_000
                )
                .await,
            Err(ClusterError::Provider {
                kind: cluster_sdk::ProviderErrorKind::Other,
                ..
            })
        ));
        assert!(matches!(
            cache.get("k").await,
            Err(ClusterError::Provider {
                kind: cluster_sdk::ProviderErrorKind::Other,
                ..
            })
        ));
        assert_eq!(methods(&seen), [Method::GET]);
        cache.stop().await;
    }

    #[derive(Clone, Copy)]
    enum RenewalRace {
        PrepareResponseLost,
        ClockLossDuringPrepare,
        CloseBeforeConfirm,
        ConfirmResponseLost,
    }

    #[allow(
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        reason = "keeps the scripted transport and its assertions together"
    )]
    async fn deadline_renewal_race(race: RenewalRace) {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let stored = Arc::new(Mutex::new(Some(entry(&name, 1))));
        let delayed = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let server = tower::service_fn({
            let stored = Arc::clone(&stored);
            let delayed = Arc::clone(&delayed);
            let release = Arc::clone(&release);
            move |req: Request<Body>| {
                let (stored, delayed, release, name) = (
                    Arc::clone(&stored),
                    Arc::clone(&delayed),
                    Arc::clone(&release),
                    name.clone(),
                );
                async move {
                    let method = req.method().clone();
                    let not_found = || (404, object_not_found(GROUP, PLURAL, &name));
                    let (status, body) = match method {
                        Method::GET => stored
                            .lock()
                            .unwrap()
                            .clone()
                            .map_or_else(not_found, |entry| (200, entry)),
                        Method::DELETE => {
                            let body = request_json(req).await;
                            assert_eq!(
                                body["preconditions"],
                                json!({
                                    "resourceVersion": "101", "uid": "uid-1"
                                })
                            );
                            (200, stored.lock().unwrap().take().unwrap())
                        }
                        Method::PUT => {
                            let mut write = request_json(req).await;
                            let is_prepare =
                                write["metadata"]["annotations"][super::PREPARED_CAS].is_string();
                            if is_prepare {
                                assert_eq!(write["spec"]["version"], 1);
                                assert_eq!(write["spec"]["value"], "b2xk");
                                assert_eq!(write["metadata"]["resourceVersion"], "100");
                            } else {
                                assert_eq!(write["spec"]["version"], 2);
                                assert_eq!(write["metadata"]["resourceVersion"], "101");
                            }
                            if !is_prepare && matches!(race, RenewalRace::CloseBeforeConfirm) {
                                delayed.notify_one();
                                release.notified().await;
                            }
                            let response = {
                                let mut stored = stored.lock().unwrap();
                                if stored.as_ref().is_some_and(|entry| {
                                    entry["metadata"]["resourceVersion"]
                                        == write["metadata"]["resourceVersion"]
                                        && entry["metadata"]["uid"] == write["metadata"]["uid"]
                                }) {
                                    write["metadata"]["resourceVersion"] =
                                        json!(if is_prepare { "101" } else { "102" });
                                    *stored = Some(write.clone());
                                    (200, write)
                                } else {
                                    (
                                        409,
                                        status_body(409, "Conflict", "resource version differs"),
                                    )
                                }
                            };
                            if is_prepare && matches!(race, RenewalRace::ClockLossDuringPrepare) {
                                delayed.notify_one();
                                release.notified().await;
                            }
                            if matches!(
                                (is_prepare, race),
                                (true, RenewalRace::PrepareResponseLost)
                                    | (false, RenewalRace::ConfirmResponseLost)
                            ) {
                                delayed.notify_one();
                                std::future::pending::<()>().await;
                            }
                            response
                        }
                        _ => panic!("unexpected request: {method}"),
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                }
            }
        });
        let cache = Arc::new(cache_with_client(kube::Client::new(server, "ns")));
        assert!(cache.get("k").await.unwrap().is_some());
        let renewal = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move {
                let cutoff =
                    u64::try_from(super::Timestamp::now().as_millisecond()).unwrap() + 2_000;
                cache
                    .compare_and_swap_value_before("k", b"old", b"new", Ttl::Indefinite, cutoff)
                    .await
            }
        });
        delayed.notified().await;
        match race {
            RenewalRace::PrepareResponseLost => {
                let visible = cache.get("k").await.unwrap().unwrap();
                assert_eq!(visible.version, 1);
                assert_eq!(visible.value, b"old");
            }
            RenewalRace::ClockLossDuringPrepare => {
                detect_clock_step(&cache);
                release.notify_one();
            }
            RenewalRace::CloseBeforeConfirm => {
                assert!(cache.compare_and_delete("k", b"old").await.unwrap());
                release.notify_one();
            }
            RenewalRace::ConfirmResponseLost => {
                assert!(!cache.compare_and_delete("k", b"old").await.unwrap());
            }
        }
        let result = renewal.await.unwrap();
        match race {
            RenewalRace::ClockLossDuringPrepare => {
                assert!(matches!(
                    result,
                    Err(ClusterError::Provider {
                        kind: cluster_sdk::ProviderErrorKind::Other,
                        ..
                    })
                ));
                let visible = cache.get("k").await.unwrap().unwrap();
                assert_eq!(visible.version, 1);
                assert_eq!(visible.value, b"old");
            }
            RenewalRace::CloseBeforeConfirm => {
                assert!(matches!(result, Err(ClusterError::CasConflict { .. })));
                assert!(cache.get("k").await.unwrap().is_none());
            }
            RenewalRace::PrepareResponseLost | RenewalRace::ConfirmResponseLost => {
                assert!(matches!(
                    result,
                    Err(ClusterError::Provider {
                        kind: cluster_sdk::ProviderErrorKind::Timeout,
                        ..
                    })
                ));
                let visible = cache.get("k").await.unwrap().unwrap();
                let (value, version): (&[u8], _) = match race {
                    RenewalRace::PrepareResponseLost => (b"old", 1),
                    _ => (b"new", 2),
                };
                assert_eq!(visible.version, version);
                assert_eq!(visible.value, value);
            }
        }
        cache.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn clock_loss_while_preparing_prevents_confirm() {
        deadline_renewal_race(RenewalRace::ClockLossDuringPrepare).await;
    }

    #[tokio::test(start_paused = true)]
    async fn lost_prepare_response_keeps_old_value() {
        deadline_renewal_race(RenewalRace::PrepareResponseLost).await;
    }

    #[tokio::test(start_paused = true)]
    async fn guarded_close_before_confirm_wins() {
        deadline_renewal_race(RenewalRace::CloseBeforeConfirm).await;
    }

    #[tokio::test(start_paused = true)]
    async fn publication_is_durable_when_confirm_response_is_lost() {
        deadline_renewal_race(RenewalRace::ConfirmResponseLost).await;
    }

    fn expired(entry: &mut Value) {
        entry["spec"]["expiresAt"] = json!("1970-01-01T00:00:00Z");
    }

    #[tokio::test]
    async fn contains_rereads_when_renewal_wins_the_expiry_fence() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let mut original = entry(&name, 1);
        expired(&mut original);
        let mut renewed = entry(&name, 2);
        renewed["metadata"]["resourceVersion"] = json!("101");
        let (cache, seen) = cache(vec![
            (Method::GET, 200, original),
            (
                Method::DELETE,
                409,
                status_body(409, "Conflict", "resource version differs"),
            ),
            (Method::GET, 200, renewed),
        ]);
        assert!(cache.contains("k").await.unwrap());
        assert_eq!(methods(&seen), [Method::GET, Method::DELETE, Method::GET]);
        cache.stop().await;
    }

    #[tokio::test]
    async fn scan_uses_a_fresh_snapshot_after_an_expiry_fence_conflict() {
        let mut old = labeled_entry("cluster", "directory/k", false);
        let mut renewed = old.clone();
        renewed["metadata"]["resourceVersion"] = json!("101");
        renewed["spec"]["version"] = json!(2);
        expired(&mut old);
        let list = |items: &[&Value], next: Option<&str>| {
            json!({
                "apiVersion": format!("{GROUP}/v1"),
                "kind": "ClusterCacheEntryList",
                "metadata": { "continue": next },
                "items": items,
            })
        };
        let (cache, seen) = cache(vec![
            (
                Method::GET,
                200,
                list(&[&old, &entry("unannotated", 2)], Some("next")),
            ),
            (
                Method::DELETE,
                409,
                status_body(409, "Conflict", "resource version differs"),
            ),
            (Method::GET, 200, list(&[], None)),
            (Method::GET, 200, list(&[&renewed], None)),
        ]);
        assert_eq!(
            cache.scan_prefix("directory/").await.unwrap(),
            ["directory/k"]
        );
        assert_eq!(
            methods(&seen),
            [Method::GET, Method::DELETE, Method::GET, Method::GET]
        );
        cache.stop().await;
    }

    #[tokio::test]
    async fn a_delete_timeout_is_not_reported_as_absence() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let mut old = entry(&name, 1);
        expired(&mut old);
        let (cache, seen) = cache(vec![
            (Method::GET, 200, old),
            (
                Method::DELETE,
                504,
                status_body(504, "Timeout", "request timed out"),
            ),
        ]);
        assert!(matches!(
            cache.get("k").await,
            Err(ClusterError::Provider {
                kind: cluster_sdk::ProviderErrorKind::Timeout,
                ..
            })
        ));
        assert_eq!(methods(&seen), [Method::GET, Method::DELETE]);
        cache.stop().await;
    }

    #[tokio::test]
    async fn finalizer_delayed_deletion_is_a_durable_expiry_fence() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let mut old = entry(&name, 1);
        expired(&mut old);
        let mut terminating = old.clone();
        terminating["metadata"]["resourceVersion"] = json!("101");
        terminating["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
        let (cache, seen) = cache(vec![
            (Method::GET, 200, old),
            (Method::DELETE, 202, terminating.clone()),
            (Method::GET, 200, terminating),
        ]);
        assert!(cache.get("k").await.unwrap().is_none());
        assert!(!cache.contains("k").await.unwrap());
        assert_eq!(methods(&seen), [Method::GET, Method::DELETE, Method::GET]);
        cache.stop().await;
    }

    #[tokio::test]
    async fn an_oversized_cas_hint_evicts_the_previous_hint() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let mut oversized = entry(&name, 2);
        oversized["metadata"]["resourceVersion"] = json!("101");
        oversized["spec"]["value"] = json!("AAAA".repeat(super::MAX_CAS_HINT_BYTES));
        let (cache, _) = cache(vec![
            (Method::GET, 200, entry(&name, 1)),
            (Method::GET, 200, oversized),
        ]);
        assert!(cache.get("k").await.unwrap().is_some());
        assert!(cache.runtime.matching_cas_hint("k", b"old").is_some());
        assert!(cache.get("k").await.unwrap().is_some());
        assert!(cache.runtime.matching_cas_hint("k", b"old").is_none());
        cache.stop().await;
    }

    /// A `404` that does not name the object (e.g. the CRD is not served) stays an
    /// error and is not turned into a create.
    #[tokio::test]
    async fn put_does_not_treat_a_resource_level_404_as_a_vanished_object() {
        let name = crate::naming::lease_name("cluster", crate::naming::Seg::Cache, "k");
        let (cache, seen) = cache(vec![
            (
                Method::POST,
                409,
                status_body(409, "AlreadyExists", "already exists"),
            ),
            (Method::GET, 200, entry(&name, 4)),
            (
                Method::PUT,
                404,
                status_body(
                    404,
                    "NotFound",
                    "the server could not find the requested resource",
                ),
            ),
        ]);
        let res = cache
            .put(PutRequest {
                key: "k",
                value: b"new",
                ttl: Ttl::Indefinite,
            })
            .await;
        assert!(res.is_err(), "a resource-level 404 must stay an error");
        assert_eq!(methods(&seen), [Method::POST, Method::GET, Method::PUT]);
        cache.stop().await;
    }
}
