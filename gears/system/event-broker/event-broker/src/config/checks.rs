//! Configuration-level startup checks (feature 0005 section 2.4). Any failure stops
//! the process from starting.
//!
//! Startup failures name the field and the rule it broke. Diagnostics include
//! registry names and GTS routing keys after validation. Process diagnostics
//! identify the rejected field using a fixed path.
//!
//! C1 and C2 need the linked providers and are enforced where the registry is
//! built, `crate::infra::backend::Registry::build`. C10's half on the gear's
//! own database needs the opened database, and [`gear_database`] is called
//! where it is known.

use std::collections::{BTreeMap, BTreeSet};

use event_broker_sdk::gts::TopicV1;
use sea_orm::DbBackend;
use toolkit_db::{SqliteJournalMode, SqliteSettings, SqliteTransactionMode};
use toolkit_gts::GtsSchema;

use super::{BackendEntry, DeploymentMode, EventBrokerConfig, ProcessClusterConfig, ProcessConfig};
use crate::domain::backend::{self, Routing};
use crate::domain::outbox::{INGEST_QUEUE_NAME, OutboxPartitions};

/// The request deadline the ingest-serving publish routes declare to
/// api-gateway via `OperationBuilder::request_timeout`. Longer than
/// the gateway's `defaults.request_timeout` (30s) so a synchronous publish can
/// hold its response head open for [`MAX_PUBLISH_WAIT_SECS`] plus the broker's
/// pre-wait work (authn, authz, validation, the enqueue transaction).
pub const PUBLISH_ROUTE_TIMEOUT_SECS: u64 = 60;

/// The request deadline the dispatcher's publish-forwarding routes declare.
/// A cluster publish crosses two gateways: the dispatcher host's first, then
/// the ingest host's. The outer deadline must cover the dispatch hop (the
/// upstream connect is bounded at 5s in `infra::dispatcher::forward`) on top
/// of the upstream's own [`PUBLISH_ROUTE_TIMEOUT_SECS`].
pub const DISPATCHER_PUBLISH_ROUTE_TIMEOUT_SECS: u64 = 75;

/// The largest `publish.max_wait_secs` an ingest-serving instance accepts. A
/// synchronous publish holds its HTTP response head open until the events are
/// stored or the wait elapses, and every event route sits behind api-gateway,
/// which answers `504` when the request's deadline expires - twice in cluster,
/// where the request crosses the dispatcher host's gateway and then the ingest
/// host's. A hold that outlasts that deadline turns a slow backend into a
/// `504` *after* the event is already committed, which a retrying client then
/// publishes again. The publish routes declare a 60s deadline
/// ([`PUBLISH_ROUTE_TIMEOUT_SECS`]); capping the hold at 50s leaves the
/// broker's pre-wait work inside it. Enforced in every mode that serves ingest
/// ([`DeploymentMode::ingest_active`]); the non-ingest roles never enqueue, so
/// they carry the section without being subject to it.
///
/// [`DeploymentMode::ingest_active`]: crate::config::DeploymentMode::ingest_active
pub const MAX_PUBLISH_WAIT_SECS: u32 = 50;

/// The deployment as the checks proved it: every name valid, every route
/// naming an entry, the instance-less route present, every entry routed to.
/// Constructed only by [`check`].
#[derive(Debug, Clone)]
pub struct Deployment {
    pub backends: BTreeMap<backend::Name, BackendEntry>,
    pub routing: Routing,
    /// The `default` outbox group's partitions. Checked only where ingest
    /// runs (C8 is an ingest rule); elsewhere nothing enqueues, and it holds
    /// the default.
    pub outbox_partitions: OutboxPartitions,
}

/// A startup check that failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Process-local cluster state only serves a standalone broker.
    #[error("process.cluster.mode must be remote for distributed deployment modes")]
    MemoryProcessOutsideStandalone,

    /// The configured number of memory profiles falls outside the supported range.
    #[error("process.cluster.profiles must contain 1 to 64 names")]
    MemoryProcessProfileCount,

    /// A profile name appears more than once.
    #[error("process.cluster.profiles must contain unique names")]
    DuplicateMemoryProcessProfile,

    /// A memory profile name fails the Cluster SDK's name rule.
    #[error("process.cluster.profiles must use names matching {rule}", rule = cluster_sdk::CLUSTER_NAME_RULE)]
    InvalidMemoryProcessProfile,

    /// The memory backend needs a positive expiry sweep interval.
    #[error("process.cluster.sweep_interval must be positive")]
    ZeroMemoryProcessSweepInterval,

    /// Feature 0005 §2.1. The key itself is not reproduced: it failed
    /// validation, so nothing proves it is safe to print.
    #[error(
        "backends: key {position} (in sorted order) is not a registry name; a registry name is 1 to 255 characters of [a-zA-Z0-9_-] (feature 0005 section 2.1)"
    )]
    InvalidBackendName { position: usize },

    /// Feature 0005 §2.2. Not reproduced, for the same reason.
    #[error(
        "backend_routing: key {position} (in sorted order) is not a topic key; a key is `{base}`, the instance-less key of a topic type derived from it, or a topic instance identifier (feature 0005 section 2.2)",
        base = TopicV1::TYPE_ID
    )]
    InvalidRoutingKey { position: usize },

    /// C3.
    #[error(
        "backend_routing: the route for '{key}' names no registry entry; every route names an entry in `backends` (feature 0005 section 2.4, C3)"
    )]
    UnknownBackend { key: String },

    /// C4.
    #[error(
        "backend_routing: there is no route for `{base}`; it is required so that every topic resolves to a registry entry (feature 0005 section 2.4, C4)",
        base = TopicV1::TYPE_ID
    )]
    MissingBaseRoute,

    /// C5.
    #[error(
        "backends: entry '{name}' is named by no route; every registry entry is named by at least one route (feature 0005 section 2.4, C5)"
    )]
    UnreferencedBackend { name: backend::Name },

    /// C10. A `SQLite` file serves one process.
    #[error(
        "backends: entry '{name}' has the SQLite backend type; a SQLite backend serves a single process, so only `standalone` mode runs one (feature 0005 section 2.4, C10)"
    )]
    SqliteBackendOutsideStandalone { name: backend::Name },

    /// C10, for the gear's own database.
    #[error(
        "database: the gear's database is SQLite; a SQLite database serves a single process, so only `standalone` mode runs on one (feature 0005 section 2.4, C10)"
    )]
    SqliteGearDatabaseOutsideStandalone,

    /// Named outbox groups are not implemented: their tables would have to be
    /// created at runtime. The name is not reproduced, being unvalidated.
    #[error(
        "outbox_groups: key {position} (in sorted order) is not `default`; only the reserved group `default` is supported, and named outbox groups are not implemented yet (feature 0005 section 2.5)"
    )]
    UnsupportedOutboxGroup { position: usize },

    /// C8.
    #[error(
        "outbox_groups: group 'default' has {partitions} partitions; `partitions` is a power of 2 from 1 to 64 (feature 0005 section 2.4, C8)"
    )]
    OutboxPartitionsOutOfRange { partitions: u32 },

    /// C8.
    #[error(
        "outbox_groups: group 'default' states `topics`; `default` always carries every topic and sets nothing but `partitions` (feature 0005 section 2.4, C8)"
    )]
    DefaultOutboxGroupTopics,

    /// `publish.max_wait_secs` exceeds [`MAX_PUBLISH_WAIT_SECS`] in a mode that
    /// serves ingest (see the constant for why the hold is bounded there).
    #[error(
        "publish: max_wait_secs is {secs}; in standalone and cluster_ingest modes it is at most {max} seconds, so a synchronous publish's hold stays inside the api-gateway request deadline"
    )]
    PublishMaxWaitTooLarge { secs: u32, max: u32 },

    /// `streaming.authz_scope_ttl_secs` is not above the longest refresh lead
    /// in a mode that serves delivery: a stream's refresh worker re-evaluates
    /// a consume scope group one lead before it expires, so a shorter window
    /// would be due again the moment it is stored.
    #[error(
        "streaming: authz_scope_ttl_secs is {ttl_secs} and authz_eval_deadline_secs is {deadline_secs}; in standalone and cluster_delivery modes authz_scope_ttl_secs must be greater than 2 x authz_eval_deadline_secs + 2, so a stream's consume scope is refreshed ahead of its expiry"
    )]
    ScopeTtlTooShort { ttl_secs: u32, deadline_secs: u32 },
}

impl EventBrokerConfig {
    /// Validates process options before the selected cluster client can start.
    ///
    /// # Errors
    ///
    /// Memory requires standalone mode, 1 through 64 unique Cluster SDK profile
    /// names and a positive sweep interval.
    pub fn check_process(&self, mode: DeploymentMode) -> Result<(), Error> {
        let Some(ProcessConfig {
            cluster:
                ProcessClusterConfig::Memory {
                    profiles,
                    sweep_interval,
                },
        }) = &self.process
        else {
            return Ok(());
        };

        if mode != DeploymentMode::Standalone {
            return Err(Error::MemoryProcessOutsideStandalone);
        }
        if !(1..=64).contains(&profiles.len()) {
            return Err(Error::MemoryProcessProfileCount);
        }
        let mut unique_profiles = BTreeSet::new();
        for profile in profiles {
            if !cluster_sdk::is_valid_cluster_name(profile) {
                return Err(Error::InvalidMemoryProcessProfile);
            }
            if !unique_profiles.insert(profile) {
                return Err(Error::DuplicateMemoryProcessProfile);
            }
        }
        if sweep_interval.is_zero() {
            return Err(Error::ZeroMemoryProcessSweepInterval);
        }
        Ok(())
    }
}

/// Runs every configuration-level check this instance's role is subject to.
///
/// `None` for `cluster_dispatcher`: it holds no registry and no routing, so
/// it carries the sections without being subject to their rules.
///
/// # Errors
///
/// Process options are checked first in every role. The first remaining
/// rule the configuration breaks, checked in this order: in the
/// ingest-serving modes (`standalone` and `cluster_ingest`), the
/// synchronous-publish cap ([`MAX_PUBLISH_WAIT_SECS`]); in the
/// delivery-serving modes (`standalone` and `cluster_delivery`), the consume
/// scope TTL against the refresh lead
/// ([`StreamingConfig::outlasts_refresh_lead`]); registry names; each
/// routing key in sorted order, its form and then its target (C3); the
/// instance-less route (C4); unreferenced entries (C5); outside `standalone`, a
/// `SQLite` entry (C10); and, where ingest runs, the outbox groups - a group
/// other than `default`, then the partition count, then `topics` (C8).
///
/// [`StreamingConfig::outlasts_refresh_lead`]: super::StreamingConfig::outlasts_refresh_lead
pub fn check(cfg: &EventBrokerConfig, mode: DeploymentMode) -> Result<Option<Deployment>, Error> {
    cfg.check_process(mode)?;
    if mode.backend_role().is_none() {
        return Ok(None);
    }
    // The sync-publish hold is bounded wherever ingest runs; see
    // `MAX_PUBLISH_WAIT_SECS`.
    if mode.ingest_active() && cfg.publish.max_wait_secs > MAX_PUBLISH_WAIT_SECS {
        return Err(Error::PublishMaxWaitTooLarge {
            secs: cfg.publish.max_wait_secs,
            max: MAX_PUBLISH_WAIT_SECS,
        });
    }
    // A stream's consume scope is refreshed wherever delivery runs; see
    // `StreamingConfig::outlasts_refresh_lead`.
    if mode.delivery_active() && !cfg.streaming.outlasts_refresh_lead() {
        return Err(Error::ScopeTtlTooShort {
            ttl_secs: cfg.streaming.authz_scope_ttl_secs,
            deadline_secs: cfg.streaming.authz_eval_deadline_secs,
        });
    }
    let backends = backends(cfg)?;
    let routing = routing(cfg)?;

    let routed: BTreeSet<&backend::Name> = routing.names().collect();
    if let Some(name) = backends.keys().find(|name| !routed.contains(name)) {
        return Err(Error::UnreferencedBackend { name: name.clone() });
    }
    if mode != DeploymentMode::Standalone
        && let Some(name) = backends
            .iter()
            .find(|(_, entry)| entry.r#type.as_ref() == sqlite_event_broker_plugin::BACKEND_TYPE)
            .map(|(name, _)| name)
    {
        return Err(Error::SqliteBackendOutsideStandalone { name: name.clone() });
    }
    let outbox_partitions = if mode.ingest_active() {
        outbox_partitions(cfg)?
    } else {
        OutboxPartitions::DEFAULT
    };
    Ok(Some(Deployment {
        backends,
        routing,
        outbox_partitions,
    }))
}

/// C10 for the gear's own database: every mode but `standalone` refuses a
/// `SQLite` one, `cluster_dispatcher` included.
///
/// # Errors
/// [`Error::SqliteGearDatabaseOutsideStandalone`] for a `SQLite` database
/// outside `standalone`.
pub fn gear_database(mode: DeploymentMode, engine: DbBackend) -> Result<(), Error> {
    if mode != DeploymentMode::Standalone && engine == DbBackend::Sqlite {
        return Err(Error::SqliteGearDatabaseOutsideStandalone);
    }
    Ok(())
}

/// The `params` a `SQLite` gear database should be given and is not, each with
/// what the broker does without it. Not a refusal: the broker works without
/// them, slowly and with errors under load.
#[must_use]
pub fn missing_sqlite_params(settings: &SqliteSettings) -> Vec<&'static str> {
    let mut missing = Vec::new();
    // It has one connection and no disk to wait for.
    if settings.in_memory {
        return missing;
    }
    if settings.journal_mode != SqliteJournalMode::Wal {
        missing.push(
            "journal_mode: \"WAL\" (without it reads wait for every commit and a publish syncs the disk many times, so on a slow disk a publish with `Prefer: wait` is answered 202 instead of 201)",
        );
    }
    if settings.transaction_mode == SqliteTransactionMode::Deferred {
        missing.push(
            "transaction_mode: \"immediate\" (without it a transaction that reads and then writes fails with \"database is locked\" while another one writes, whatever the busy_timeout; when that hits the broker's own start, every publish is answered 503)",
        );
    }
    missing
}

/// The `default` group's partitions: C8, and no group but `default`.
fn outbox_partitions(cfg: &EventBrokerConfig) -> Result<OutboxPartitions, Error> {
    if let Some(position) = cfg
        .outbox_groups
        .keys()
        .position(|name| name != INGEST_QUEUE_NAME)
    {
        return Err(Error::UnsupportedOutboxGroup { position });
    }
    let Some(entry) = cfg.outbox_groups.get(INGEST_QUEUE_NAME) else {
        return Ok(OutboxPartitions::DEFAULT);
    };
    let partitions =
        OutboxPartitions::new(entry.partitions).ok_or(Error::OutboxPartitionsOutOfRange {
            partitions: entry.partitions,
        })?;
    if entry.topics.is_some() {
        return Err(Error::DefaultOutboxGroupTopics);
    }
    Ok(partitions)
}

/// The routing alone: registry names, routing keys, C3 and C4. Exposed for
/// the specification refresh, which resolves every topic's route against the
/// configuration it was started with.
///
/// # Errors
/// As [`check`], short of C5.
pub fn routing(cfg: &EventBrokerConfig) -> Result<Routing, Error> {
    let backends = backends(cfg)?;
    let mut base = None;
    let mut keyed = BTreeMap::new();
    for (position, (key, target)) in cfg.backend_routing.iter().enumerate() {
        if !is_topic_key(key) {
            return Err(Error::InvalidRoutingKey { position });
        }
        let name = backend::Name::parse(target)
            .ok()
            .filter(|name| backends.contains_key(name))
            .ok_or_else(|| Error::UnknownBackend { key: key.clone() })?;
        if key == TopicV1::TYPE_ID {
            base = Some(name);
        } else {
            keyed.insert(key.clone(), name);
        }
    }
    let base = base.ok_or(Error::MissingBaseRoute)?;
    Ok(Routing::new(base, keyed))
}

fn backends(cfg: &EventBrokerConfig) -> Result<BTreeMap<backend::Name, BackendEntry>, Error> {
    cfg.backends
        .iter()
        .enumerate()
        .map(|(position, (name, entry))| {
            backend::Name::parse(name)
                .map(|name| (name, entry.clone()))
                .map_err(|_| Error::InvalidBackendName { position })
        })
        .collect()
}

/// A GTS identifier under the topic base: the base itself, a type derived
/// from it, or a topic instance.
fn is_topic_key(key: &str) -> bool {
    key.starts_with(TopicV1::TYPE_ID) && gts::GtsId::try_new(key).is_ok()
}

#[cfg(test)]
#[path = "checks_tests.rs"]
mod checks_tests;
