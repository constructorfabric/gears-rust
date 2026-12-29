//! Operator-facing configuration schema for the service-discovery gear.

use serde::Deserialize;
use std::collections::HashMap;
use std::time::Duration;

use cf_system_sdks::directory::DIRECTORY_SERVICE_NAME;
use toolkit::runtime::ScopedContractPolicy;

/// Default lease TTL and grace: a crashed instance stops being
/// preferred within `ttl` and becomes unobservable within `ttl + grace`.
const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(30);
const DEFAULT_LEASE_GRACE: Duration = Duration::from_secs(30);

/// Smallest lease TTL a client can renew reliably. Clients pace renewals at
/// `ttl / 3`, floored at 1s so a tiny TTL cannot turn the renewal loop into a
/// hot loop (`PresenceManager::renewal_interval`). Below 3s that floor would
/// make the first renewal land at or after the lease expires, so a healthy
/// worker could vanish between heartbeats; reject such a TTL at startup rather
/// than let it flap in production.
const MIN_LEASE_TTL: Duration = Duration::from_secs(3);

/// Largest lease TTL and grace accepted. An hour is already far past anything
/// useful: a TTL beyond it keeps a crashed instance preferred for that long and
/// defeats liveness detection, and a grace beyond it (the sweeper cadence)
/// leaves dead records resident. Rejecting at startup turns an operator typo
/// (`30h` for `30s`) or an absurd humantime value into a loud failure rather
/// than silently degraded liveness.
const MAX_LEASE_TTL: Duration = Duration::from_secs(3600);
const MAX_LEASE_GRACE: Duration = Duration::from_secs(3600);

const fn default_lease_ttl() -> Duration {
    DEFAULT_LEASE_TTL
}
const fn default_lease_grace() -> Duration {
    DEFAULT_LEASE_GRACE
}

/// Instance-lease policy (`gears.service-discovery.config.lease`,
/// `cpt-cf-adr-directory-persistence-and-replication`).
///
/// Durations are humantime strings (e.g. `30s`). Both default to 30s.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseConfig {
    /// How long a registration or heartbeat keeps an instance observable.
    #[serde(default = "default_lease_ttl", with = "humantime_serde")]
    pub ttl: Duration,
    /// Extra window after `ttl` during which the instance reads as
    /// `Quarantined` before it becomes unobservable.
    #[serde(default = "default_lease_grace", with = "humantime_serde")]
    pub grace: Duration,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            ttl: DEFAULT_LEASE_TTL,
            grace: DEFAULT_LEASE_GRACE,
        }
    }
}

impl LeaseConfig {
    /// Reject a lease policy a client cannot renew before it expires, or one
    /// large enough to break liveness or overflow the directory's clock.
    ///
    /// A `ttl` below [`MIN_LEASE_TTL`] cannot be renewed in time given the
    /// client's `ttl / 3` cadence and its 1s renewal floor, so a healthy worker
    /// would disappear between heartbeats. A `ttl` above [`MAX_LEASE_TTL`] or a
    /// `grace` above [`MAX_LEASE_GRACE`] is operationally useless — a crashed
    /// instance stays preferred, or dead records never sweep — and usually a
    /// units typo. Caught at startup so a misconfigured cluster fails loudly
    /// instead of silently degrading liveness.
    ///
    /// # Errors
    /// Returns an error naming the offending value when `ttl` is below the
    /// supported minimum or above the maximum, or when `grace` exceeds its
    /// maximum.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.ttl >= MIN_LEASE_TTL,
            "gears.service-discovery.config.lease.ttl is {:?}, below the {:?} minimum: \
             clients renew at ttl/3 (floored at 1s), so a smaller TTL expires between \
             heartbeats and a healthy worker would be dropped",
            self.ttl,
            MIN_LEASE_TTL,
        );
        anyhow::ensure!(
            self.ttl <= MAX_LEASE_TTL,
            "gears.service-discovery.config.lease.ttl is {:?}, above the {:?} maximum: \
             a crashed instance would stay preferred for that long, defeating liveness",
            self.ttl,
            MAX_LEASE_TTL,
        );
        anyhow::ensure!(
            self.grace <= MAX_LEASE_GRACE,
            "gears.service-discovery.config.lease.grace is {:?}, above the {:?} maximum: \
             dead records would stay resident for that long before the sweeper reclaims them",
            self.grace,
            MAX_LEASE_GRACE,
        );
        Ok(())
    }
}

/// The gear's config section (`gears.service-discovery.config`).
///
/// `deny_unknown_fields` so a misspelled key (e.g. `trusted_registrar`) fails at
/// startup instead of silently deserializing to an empty set.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceDiscoveryConfig {
    /// Persistent directory storage. Defaults to process-local memory.
    #[serde(default)]
    pub storage: StorageConfig,
    /// Peer identities permitted to act on any gear's registration (see
    /// [`crate::server::make_directory_service`]). Empty by default.
    #[serde(default)]
    pub trusted_registrars: Vec<String>,
    /// Platform-controlled Kubernetes namespaces a `ServiceAccount` peer must
    /// live in to register.
    ///
    /// Empty **disables** the namespace check (name-only fallback): a
    /// `ServiceAccount` named `billing` from *any* namespace is then authorized
    /// for gear `billing`. Set this in any cluster where untrusted workloads can
    /// mint tokens, or a tenant SA sharing a gear's name could take over its
    /// registration.
    #[serde(default)]
    pub platform_namespaces: Vec<String>,
    /// SPIFFE trust domains a workload peer must belong to.
    ///
    /// Empty **disables** the trust-domain check (name-only fallback): a workload
    /// named `billing` from *any* trust domain is then authorized for gear
    /// `billing`. Same guidance as `platform_namespaces`.
    #[serde(default)]
    pub trust_domains: Vec<String>,
    /// Service-name -> gear ownership, loaded before directory serving.
    /// Configure application/`OoP` names to protect them before registration.
    /// Compiled-in owners are merged later, overriding conflicting entries.
    /// Unconfigured names use first-registration ownership. Empty by default;
    /// caller authorization is checked separately.
    #[serde(default)]
    pub grpc_service_owners: HashMap<String, String>,
    /// Contracts that several gears publish, each for its own scopes, keyed by
    /// versioned contract key (e.g. `bss.ledger.RateProvider.v1`). Empty by
    /// default: no gRPC service is shared and no gear may claim a scope.
    /// Every replica sharing one store must have the same value.
    #[serde(default)]
    pub scoped_contracts: HashMap<String, ScopedContractConfig>,
    /// Instance-lease policy. Both `ttl` and `grace` default to 30s.
    #[serde(default)]
    pub lease: LeaseConfig,
}

/// Publishers of one scoped contract.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedContractConfig {
    /// Fully-qualified gRPC service the publishers share. Omit it for a
    /// contract served over REST only.
    #[serde(default)]
    pub grpc_service: Option<String>,
    /// Gear name -> complete scope strings it may publish (`gts:<instance ID>`
    /// for a GTS plugin instance).
    pub publishers: HashMap<String, Vec<String>>,
}

impl ServiceDiscoveryConfig {
    /// Build the policy described by
    /// [`scoped_contracts`](Self::scoped_contracts).
    ///
    /// # Errors
    /// Returns an error for a malformed contract, for the directory's own
    /// service, and for a `grpc_service_owners` entry that pins a scoped
    /// service to a gear outside its publishers, since no gear could then
    /// publish the service.
    pub fn scoped_contract_policy(&self) -> anyhow::Result<ScopedContractPolicy> {
        let mut policy = ScopedContractPolicy::default();
        for (contract, config) in &self.scoped_contracts {
            policy = policy.with_contract(
                contract,
                config.grpc_service.as_deref(),
                &config.publishers,
            )?;
        }
        anyhow::ensure!(
            !policy.is_scoped_service(DIRECTORY_SERVICE_NAME),
            "scoped_contracts: '{DIRECTORY_SERVICE_NAME}' is the directory itself and cannot be shared"
        );
        for (service, owner) in &self.grpc_service_owners {
            anyhow::ensure!(
                !policy.is_scoped_service(service) || policy.allows_service(service, owner),
                "grpc_service_owners pins the scoped service '{service}' to '{owner}', \
                 which is not one of its publishers in scoped_contracts"
            );
        }
        Ok(policy)
    }
}

/// Shared cache plugin selection for service-discovery.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Backend to use. `memory` keeps the existing single-process behavior.
    ///
    /// Required once a `storage` section is present: a section that supplies a
    /// plugin block (e.g. `storage.postgres`) but omits `backend` would
    /// otherwise silently select `memory` and ignore that block, leaving
    /// replicas on separate local directories. An omitted `storage` section
    /// still defaults to `memory` via [`StorageConfig::default`], which does not
    /// go through this field.
    pub backend: StorageBackend,
    /// The selected plugin's own configuration.
    #[serde(default)]
    #[cfg_attr(
        not(feature = "storage-k8s"),
        allow(
            dead_code,
            reason = "the field is read only when the k8s backend is compiled in"
        )
    )]
    pub k8s: Option<serde_json::Value>,
    /// The selected plugin's own configuration.
    #[serde(default)]
    #[cfg_attr(
        not(feature = "storage-postgres"),
        allow(
            dead_code,
            reason = "the field is read only when the postgres backend is compiled in"
        )
    )]
    pub postgres: Option<serde_json::Value>,
    /// The Redis plugin configuration. `wait_replicas` must be zero or omitted
    /// because the directory requires a linearizable single-node cache.
    /// The directory enables `value_watch_notifications` unless explicitly disabled.
    #[serde(default)]
    #[cfg_attr(
        not(feature = "storage-redis"),
        allow(
            dead_code,
            reason = "the field is read only when the redis backend is compiled in"
        )
    )]
    pub redis: Option<serde_json::Value>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            backend: StorageBackend::Memory,
            k8s: None,
            postgres: None,
            redis: None,
        }
    }
}

/// Storage mode selected at startup.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageBackend {
    /// Local in-memory directory.
    #[default]
    Memory,
    /// Kubernetes-backed shared directory.
    K8s,
    /// PostgreSQL-backed shared directory.
    Postgres,
    /// Redis-backed shared directory.
    Redis,
}

#[cfg(test)]
mod tests {
    use super::{
        LeaseConfig, MAX_LEASE_GRACE, MAX_LEASE_TTL, MIN_LEASE_TTL, ServiceDiscoveryConfig,
        StorageBackend, StorageConfig,
    };
    use std::time::Duration;

    #[test]
    fn omitted_storage_section_defaults_to_memory() {
        let cfg: ServiceDiscoveryConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(cfg.storage.backend, StorageBackend::Memory);
    }

    fn scoped_config(extra: &serde_json::Value) -> serde_json::Value {
        let mut config = serde_json::json!({
            "scoped_contracts": {
                "bss.ledger.RateProvider.v1": {
                    "grpc_service": "bss.ledger.v1.RateProvider",
                    "publishers": { "ecb": ["gts:ecb"], "bank": ["gts:bank"] }
                }
            }
        });
        let fields = extra.as_object().unwrap().clone();
        config.as_object_mut().unwrap().extend(fields);
        config
    }

    fn scoped_policy(
        config: serde_json::Value,
    ) -> anyhow::Result<toolkit::runtime::ScopedContractPolicy> {
        serde_json::from_value::<ServiceDiscoveryConfig>(config)?.scoped_contract_policy()
    }

    #[test]
    fn scoped_contracts_build_the_publisher_policy() {
        const SERVICE: &str = "bss.ledger.v1.RateProvider";
        let empty = scoped_policy(serde_json::json!({})).unwrap();
        assert!(!empty.is_scoped_service(SERVICE));

        // A pin to one of the publishers narrows the service and is accepted.
        let pin = serde_json::json!({ "grpc_service_owners": { SERVICE: "ecb" } });
        for config in [scoped_config(&serde_json::json!({})), scoped_config(&pin)] {
            let policy = scoped_policy(config).unwrap();
            assert_eq!(policy.service_publishers(SERVICE), ["bank", "ecb"]);
            let claim = |scope| {
                toolkit::directory::ScopedContract::new("bss.ledger.RateProvider.v1", scope)
                    .unwrap()
                    .labels()
            };
            policy.check_claim("ecb", &claim("gts:ecb")).unwrap();
            assert!(policy.check_claim("ecb", &claim("gts:bank")).is_err());
        }
    }

    #[test]
    fn unusable_scoped_contracts_fail_at_startup() {
        let contract = |value: serde_json::Value| serde_json::json!({ "scoped_contracts": { "billing.Rates.v1": value } });
        for config in [
            contract(serde_json::json!({})),
            contract(serde_json::json!({ "publishers": {} })),
            contract(serde_json::json!({ "publishers": { "ecb": [] } })),
            contract(serde_json::json!({ "publishers": { "ecb": ["gts:ecb"] }, "service": "x" })),
            contract(serde_json::json!({
                "grpc_service": cf_system_sdks::directory::DIRECTORY_SERVICE_NAME,
                "publishers": { "ecb": ["gts:ecb"] }
            })),
            scoped_config(&serde_json::json!({
                "grpc_service_owners": { "bss.ledger.v1.RateProvider": "other" }
            })),
        ] {
            assert!(scoped_policy(config.clone()).is_err(), "{config}");
        }
    }

    #[test]
    fn storage_section_requires_an_explicit_backend() {
        // A plugin block without `backend` must not silently fall back to
        // `memory` and ignore the block.
        let err = serde_json::from_value::<StorageConfig>(serde_json::json!({
            "postgres": { "connection_string": "postgres://db/gears" }
        }))
        .expect_err("a storage section without `backend` must be rejected");
        assert!(
            err.to_string().contains("backend"),
            "the error should name the missing field, got: {err}"
        );
    }

    #[test]
    fn storage_section_accepts_an_explicit_backend() {
        let cfg: StorageConfig = serde_json::from_value(serde_json::json!({
            "backend": "postgres",
            "postgres": { "connection_string": "postgres://db/gears" }
        }))
        .unwrap();
        assert_eq!(cfg.backend, StorageBackend::Postgres);
    }

    #[test]
    fn lease_default_is_valid() {
        LeaseConfig::default()
            .validate()
            .expect("the default lease policy must be valid");
    }

    #[test]
    fn lease_rejects_a_ttl_below_the_minimum() {
        let cfg = LeaseConfig {
            ttl: Duration::from_millis(500),
            grace: Duration::ZERO,
        };
        let err = cfg
            .validate()
            .expect_err("a sub-second TTL clients cannot renew must be rejected");
        assert!(
            err.to_string().contains("lease.ttl"),
            "the error should name the offending field, got: {err}"
        );
    }

    #[test]
    fn lease_accepts_the_minimum_ttl() {
        LeaseConfig {
            ttl: MIN_LEASE_TTL,
            grace: Duration::ZERO,
        }
        .validate()
        .expect("exactly the minimum TTL is supported");
    }

    #[test]
    fn lease_rejects_a_ttl_above_the_maximum() {
        // A TTL past the maximum (e.g. a `30h`-for-`30s` typo) keeps a crashed
        // instance preferred far too long; reject it at startup.
        let cfg = LeaseConfig {
            ttl: MAX_LEASE_TTL + Duration::from_secs(1),
            grace: Duration::ZERO,
        };
        let err = cfg
            .validate()
            .expect_err("a TTL past the maximum must be rejected");
        assert!(
            err.to_string().contains("lease.ttl"),
            "the error should name the offending field, got: {err}"
        );
    }

    #[test]
    fn lease_rejects_a_grace_above_the_maximum() {
        let cfg = LeaseConfig {
            ttl: MIN_LEASE_TTL,
            grace: MAX_LEASE_GRACE + Duration::from_secs(1),
        };
        let err = cfg
            .validate()
            .expect_err("a grace past the maximum must be rejected");
        assert!(
            err.to_string().contains("lease.grace"),
            "the error should name the offending field, got: {err}"
        );
    }

    #[test]
    fn lease_accepts_the_maximum() {
        LeaseConfig {
            ttl: MAX_LEASE_TTL,
            grace: MAX_LEASE_GRACE,
        }
        .validate()
        .expect("exactly the maximum TTL and grace are supported");
    }
}
