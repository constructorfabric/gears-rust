#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
//! Single source of truth for the database (and k3s) container images this
//! workspace's integration tests start.
//!
//! Every fixture that brings up a database goes through this crate, so a
//! version change is one edit here instead of a grep across ~240 call sites
//! (<https://github.com/constructorfabric/gears-rust/issues/4616>).
//!
//! # Why not `Postgres::default()`
//!
//! `testcontainers-modules` hardcodes its own tags — `postgres:11-alpine` and
//! `mysql:8.1`, both long past end of life. Calling the default constructor
//! pins the database version transitively, through `Cargo.lock`: bumping
//! `testcontainers-modules` then changes the database under every test in the
//! repository with nothing in the diff to show it. [`postgres()`] and
//! [`mysql()`] delegate to those same images but override the tag with the
//! constants below, so the version is stated in one place and reviewed like
//! any other change.
//!
//! # Overrides
//!
//! Each tag can be overridden by an environment variable, so CI can run a
//! version matrix without touching code:
//!
//! | Variable | Overrides |
//! |---|---|
//! | `GEARS_TEST_PG_TAG` | [`POSTGRES_TAG`] |
//! | `GEARS_TEST_PG_GRAPH_TAG` | [`POSTGRES_GRAPH_TAG`] |
//! | `GEARS_TEST_MYSQL_TAG` | [`MYSQL_TAG`] |
//! | `GEARS_TEST_TIMESCALEDB_TAG` | [`TIMESCALEDB_TAG`] |
//! | `GEARS_TEST_MARIADB_TAG` | [`MARIADB_TAG`] |
//! | `GEARS_TEST_CLICKHOUSE_TAG` | [`CLICKHOUSE_TAG`] |
//! | `GEARS_TEST_REDIS_TAG` | [`REDIS_TAG`] |
//! | `GEARS_TEST_KAFKA_TAG` | [`KAFKA_TAG`] |
//! | `GEARS_TEST_VAULT_IMAGE` | [`VAULT_IMAGE`] |
//! | `GEARS_TEST_VAULT_TAG` | [`VAULT_TAG`] |
//! | `GEARS_TEST_K3S_TAG` | [`K3S_TAG`] |
//!
//! An unset *or empty* variable means "use the constant". For k3s, the
//! deprecated `K8S_PLUGIN_K3S_TAG` is still honored when `GEARS_TEST_K3S_TAG`
//! is unset.
//!
//! Only concrete tags belong in the constants below. A floating alias such as
//! `lts` or `latest` re-points under CI with nothing in the diff to show it,
//! which is the same silent drift as `Postgres::default()`.
//!
//! # Usage
//!
//! Callers keep their own `testcontainers` dev-dependency for the runner and
//! extension traits; this crate deliberately does not re-export them, so the
//! banned `Postgres::default()` stays out of reach through `test_containers::`.
//!
//! ```no_run
//! use testcontainers::runners::AsyncRunner;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Bare, on the pinned tag:
//! let container = test_containers::postgres().start().await?;
//!
//! // Extra settings chain on as usual — the helper returns a
//! // `ContainerRequest`, which `ImageExt` is implemented for:
//! use testcontainers::ImageExt;
//! let container = test_containers::postgres()
//!     .with_env_var("POSTGRES_DB", "app")
//!     .start()
//!     .await?;
//! # Ok(())
//! # }
//! ```

use std::path::Path;
use std::time::Duration;

use testcontainers::{ContainerRequest, GenericImage, ImageExt, core::Mount};
use testcontainers_modules::{
    k3s::K3s, kafka::apache::Kafka, mysql::Mysql, postgres::Postgres, redis::Redis,
};

/// A `PostgreSQL` request with its data directory on a tmpfs: a test database
/// needs no durability (the module already sets `fsync=off`), and initdb and
/// every write then skip the runner's disk. `/var/lib/postgresql` covers both
/// the pre-18 `data` directory and 18's versioned `PGDATA`.
fn postgres_in_memory(request: ContainerRequest<Postgres>) -> ContainerRequest<Postgres> {
    request.with_mount(Mount::tmpfs_mount("/var/lib/postgresql"))
}

/// Tag of the official `postgres` image. The workspace floor.
pub const POSTGRES_TAG: &str = "18-alpine";

/// Tag of the `postgres` image for `toolkit-db`'s `SQL/PGQ` suite. A beta on
/// purpose: 19 GA ships without `SQL/PGQ` (gears-rust #5343).
pub const POSTGRES_GRAPH_TAG: &str = "19beta3-alpine";

/// Tag of the official `mysql` image.
///
/// 9.7 was verified to still emit both literals
/// `testcontainers-modules`' `Mysql::ready_conditions()` waits on
/// (`X Plugin ready for connections. Bind-address` and
/// `/usr/sbin/mysqld: ready for connections.`) — a reword there would hang
/// every container to its timeout rather than fail fast.
pub const MYSQL_TAG: &str = "9.7";

/// Repository of the `TimescaleDB` image (not on Docker Hub's official list,
/// so the name is spelled out rather than derived from an image module).
pub const TIMESCALEDB_IMAGE: &str = "timescale/timescaledb";

/// Tag of the `TimescaleDB` image.
///
/// Keep in sync with `TimescaleDbSidecar.IMAGE` in
/// `testing/e2e/lib/sidecars.py`: a skew means the plugin's migrations are
/// validated against a different `PostgreSQL` major than E2E runs.
pub const TIMESCALEDB_TAG: &str = "2.29.2-pg18";

/// Repository of the `MariaDB` image.
pub const MARIADB_IMAGE: &str = "mariadb";

/// Tag of the `MariaDB` image.
///
/// A concrete version, not the `lts` alias this replaced: an alias re-points
/// across major versions on any pull, so the bench would silently change
/// engines with nothing in the diff.
pub const MARIADB_TAG: &str = "11.8";

/// Repository of the `ClickHouse` server image.
pub const CLICKHOUSE_IMAGE: &str = "clickhouse/clickhouse-server";

/// Tag of the `ClickHouse` server image.
///
/// Keep in sync with `ClickHouseSidecar` in `testing/e2e/lib/sidecars.py`: a
/// skew means the plugin's schema `DDL` is validated against a different
/// `ClickHouse` version than `E2E` runs.
pub const CLICKHOUSE_TAG: &str = "25.6";

/// Tag of the official `redis` image.
///
/// Pinned to a minor: `8-alpine` moved to 8.12, which made
/// `cluster-bus-port-protected-mode` default to `yes` and broke the
/// redis-cluster-plugin Cluster fixture. That fixture now passes the option,
/// which Redis before 8.12 rejects at startup.
pub const REDIS_TAG: &str = "8.12-alpine";

/// Tag of the official `apache/kafka` (JVM) image, run as a single `KRaft`
/// node. Its `Kafka Server started` log line is what the image module waits
/// on.
pub const KAFKA_TAG: &str = "4.3.1";

/// Tag of the `rancher/k3s` image.
///
/// Newer than the module's own default (v1.28) on purpose: from 1.34 a guarded
/// `PUT` on a custom resource deleted since the read answers `404` rather than
/// `409`, and the k8s cluster plugin's suite covers that path. Run against a
/// 1.33 or older tag through [`ENV_K3S_TAG`] for the `409` path.
pub const K3S_TAG: &str = "v1.37.1-k3s1";

/// Repository of the `netshoot` image: `tc` for the benchmarks that add
/// round-trip time to a database container (`netem`, run with `NET_ADMIN`
/// in that container's network namespace).
pub const NETSHOOT_IMAGE: &str = "nicolaka/netshoot";

/// Tag of the `netshoot` image, with its digest.
///
/// A third-party image run with `NET_ADMIN`, so it is pinned to the content
/// and not only the name: `latest` would change both the code given network
/// rights and the `tc` build two compared runs were shaped with. `v0.16` is
/// the image the graph-storage runs on gears-rust #5517 used.
pub const NETSHOOT_TAG: &str =
    "v0.16@sha256:b09d9b21381f47a79b3cbcb30da25266dc17186ea00ae65e99fdc51396f48e70";

/// Repository of the `HashiCorp` `Vault` server image.
pub const VAULT_IMAGE: &str = "hashicorp/vault";

/// Tag of the `Vault` server image.
///
/// Used by the `Docker` suites of the `CredStore` `Vault` plugin, which the CI
/// lane `credstore-vault` runs on this tag; no `E2E` sidecar pins it, so there
/// is no second copy to keep in sync.
pub const VAULT_TAG: &str = "2.1.1";

/// Environment variable overriding [`POSTGRES_TAG`].
pub const ENV_POSTGRES_TAG: &str = "GEARS_TEST_PG_TAG";
/// Environment variable overriding [`POSTGRES_GRAPH_TAG`].
pub const ENV_POSTGRES_GRAPH_TAG: &str = "GEARS_TEST_PG_GRAPH_TAG";
/// Environment variable overriding [`MYSQL_TAG`].
pub const ENV_MYSQL_TAG: &str = "GEARS_TEST_MYSQL_TAG";
/// Environment variable overriding [`TIMESCALEDB_TAG`].
pub const ENV_TIMESCALEDB_TAG: &str = "GEARS_TEST_TIMESCALEDB_TAG";
/// Environment variable overriding [`MARIADB_TAG`].
pub const ENV_MARIADB_TAG: &str = "GEARS_TEST_MARIADB_TAG";
/// Environment variable overriding [`CLICKHOUSE_TAG`].
pub const ENV_CLICKHOUSE_TAG: &str = "GEARS_TEST_CLICKHOUSE_TAG";
/// Environment variable overriding [`REDIS_TAG`].
pub const ENV_REDIS_TAG: &str = "GEARS_TEST_REDIS_TAG";
/// Environment variable overriding [`KAFKA_TAG`].
pub const ENV_KAFKA_TAG: &str = "GEARS_TEST_KAFKA_TAG";
/// Environment variable overriding [`K3S_TAG`].
pub const ENV_K3S_TAG: &str = "GEARS_TEST_K3S_TAG";
/// Deprecated override for [`K3S_TAG`], formerly read by the k8s cluster
/// plugin's integration suite. Still honored when [`ENV_K3S_TAG`] is unset so
/// existing CI and local setups keep testing the version they ask for.
pub const ENV_K3S_TAG_LEGACY: &str = "K8S_PLUGIN_K3S_TAG";
/// Environment variable overriding [`NETSHOOT_TAG`].
pub const ENV_NETSHOOT_TAG: &str = "GEARS_TEST_NETSHOOT_TAG";
/// Environment variable overriding [`VAULT_IMAGE`].
pub const ENV_VAULT_IMAGE: &str = "GEARS_TEST_VAULT_IMAGE";
/// Environment variable overriding [`VAULT_TAG`].
pub const ENV_VAULT_TAG: &str = "GEARS_TEST_VAULT_TAG";

/// Environment variable turning an unavailable `PostgreSQL` 19 image into a
/// failure instead of a skip. See [`graph_lane_required()`].
pub const ENV_GRAPH_LANE_REQUIRED: &str = "GEARS_TEST_PG_GRAPH_REQUIRED";

/// Resolves an override against a default. Split out from the public tag
/// accessors so the precedence rule is unit-testable without mutating the
/// process environment (`std::env::set_var` is `unsafe` on edition 2024, and
/// this workspace forbids `unsafe_code`).
fn tag_from(override_value: Option<String>, default: &str) -> String {
    override_value.unwrap_or_else(|| default.to_owned())
}

/// Reads `var`, treating unset and empty alike: both yield `None`, so the
/// caller falls back to the pinned constant.
///
/// A value that is set but not valid Unicode is a mistake worth surfacing
/// rather than absorbing — silently falling back would run the suite against a
/// different image than the operator asked for, which is the failure mode this
/// crate exists to end.
fn env_override(var: &str) -> Option<String> {
    match std::env::var(var) {
        Ok(value) if value.is_empty() => None,
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(raw)) => {
            panic!(
                "{var} is set to a non-UTF-8 value ({}); expected a container tag",
                raw.display()
            )
        }
    }
}

/// `PostgreSQL` tag in effect, honoring `GEARS_TEST_PG_TAG`.
#[must_use]
pub fn postgres_tag() -> String {
    tag_from(env_override(ENV_POSTGRES_TAG), POSTGRES_TAG)
}

/// Graph-lane `PostgreSQL` tag in effect, honoring `GEARS_TEST_PG_GRAPH_TAG`.
#[must_use]
pub fn postgres_graph_tag() -> String {
    tag_from(env_override(ENV_POSTGRES_GRAPH_TAG), POSTGRES_GRAPH_TAG)
}

/// `MySQL` tag in effect, honoring `GEARS_TEST_MYSQL_TAG`.
#[must_use]
pub fn mysql_tag() -> String {
    tag_from(env_override(ENV_MYSQL_TAG), MYSQL_TAG)
}

/// `TimescaleDB` tag in effect, honoring `GEARS_TEST_TIMESCALEDB_TAG`.
#[must_use]
pub fn timescaledb_tag() -> String {
    tag_from(env_override(ENV_TIMESCALEDB_TAG), TIMESCALEDB_TAG)
}

/// `MariaDB` tag in effect, honoring `GEARS_TEST_MARIADB_TAG`.
#[must_use]
pub fn mariadb_tag() -> String {
    tag_from(env_override(ENV_MARIADB_TAG), MARIADB_TAG)
}

/// `ClickHouse` tag in effect, honoring `GEARS_TEST_CLICKHOUSE_TAG`.
#[must_use]
pub fn clickhouse_tag() -> String {
    tag_from(env_override(ENV_CLICKHOUSE_TAG), CLICKHOUSE_TAG)
}

/// `Redis` tag in effect, honoring `GEARS_TEST_REDIS_TAG`.
#[must_use]
pub fn redis_tag() -> String {
    tag_from(env_override(ENV_REDIS_TAG), REDIS_TAG)
}

/// Kafka tag in effect, honoring `GEARS_TEST_KAFKA_TAG`.
#[must_use]
pub fn kafka_tag() -> String {
    tag_from(env_override(ENV_KAFKA_TAG), KAFKA_TAG)
}

/// k3s tag in effect, honoring `GEARS_TEST_K3S_TAG`, then the deprecated
/// `K8S_PLUGIN_K3S_TAG`. Using the deprecated variable emits a tracing warning.
#[must_use]
pub fn k3s_tag() -> String {
    let legacy = || {
        let value = env_override(ENV_K3S_TAG_LEGACY)?;
        tracing::warn!("{ENV_K3S_TAG_LEGACY} is deprecated; set {ENV_K3S_TAG} instead");
        Some(value)
    };
    tag_from(env_override(ENV_K3S_TAG).or_else(legacy), K3S_TAG)
}

/// `netshoot` image reference in effect (`repository:tag`), honoring
/// `GEARS_TEST_NETSHOOT_TAG`. A reference rather than a request: the image is
/// run by `docker run` beside a container, not started by `testcontainers`.
#[must_use]
pub fn netshoot_image() -> String {
    format!(
        "{NETSHOOT_IMAGE}:{}",
        tag_from(env_override(ENV_NETSHOOT_TAG), NETSHOOT_TAG)
    )
}

/// `Vault` image repository in effect, honoring `GEARS_TEST_VAULT_IMAGE`
/// (for example `openbao/openbao`).
#[must_use]
pub fn vault_image() -> String {
    tag_from(env_override(ENV_VAULT_IMAGE), VAULT_IMAGE)
}

/// `Vault` tag in effect, honoring `GEARS_TEST_VAULT_TAG`.
#[must_use]
pub fn vault_tag() -> String {
    tag_from(env_override(ENV_VAULT_TAG), VAULT_TAG)
}

/// A `PostgreSQL` container request on the pinned tag.
///
/// Chain `ImageExt` methods (`with_env_var`, `with_mount`, …) onto the result
/// exactly as you would onto `Postgres::default()`; the data directory is
/// already a tmpfs.
pub fn postgres() -> ContainerRequest<Postgres> {
    postgres_in_memory(ContainerRequest::from(Postgres::default()).with_tag(postgres_tag()))
}

/// A `PostgreSQL` container request on the pinned tag, with a non-default
/// database name.
///
/// `POSTGRES_DB` is an image-level setting on `Postgres`, so it has to be
/// applied before the tag override converts the image into a
/// `ContainerRequest` — which is why this exists rather than callers chaining
/// `with_db_name` onto [`postgres()`].
pub fn postgres_named(db_name: &str) -> ContainerRequest<Postgres> {
    postgres_in_memory(
        ContainerRequest::from(Postgres::default().with_db_name(db_name)).with_tag(postgres_tag()),
    )
}

/// A `PostgreSQL` container request for a suite whose migrations need a higher
/// floor than [`POSTGRES_TAG`].
///
/// `fallback` applies only when `GEARS_TEST_PG_TAG` is unset, so a CI version
/// matrix still reaches the suite — unlike chaining `.with_tag("16-alpine")`
/// onto [`postgres()`], which discards the resolved tag and makes the suite
/// invisible to the override. Delete the call once [`POSTGRES_TAG`] clears the
/// floor the caller needs.
///
/// No caller today: resource-group's PG13 floor was the last one, and the
/// workspace floor cleared it at PG 18. Kept as the escape hatch for the next
/// suite that outruns the floor, so the answer isn't a local `.with_tag(...)`
/// that silently opts out of the override.
pub fn postgres_tagged(fallback: &str) -> ContainerRequest<Postgres> {
    let tag = tag_from(env_override(ENV_POSTGRES_TAG), fallback);
    postgres_in_memory(ContainerRequest::from(Postgres::default()).with_tag(tag))
}

/// A `PostgreSQL` 19 beta container request; see [`POSTGRES_GRAPH_TAG`].
pub fn postgres_graph() -> ContainerRequest<Postgres> {
    postgres_in_memory(ContainerRequest::from(Postgres::default()).with_tag(postgres_graph_tag()))
}

/// A `MySQL` container request on the pinned tag.
///
/// The data directory is a tmpfs and `InnoDB` does not flush on commit: a test
/// database needs no durability, and `MySQL`'s first-boot initialisation is
/// otherwise bound by the runner's disk. `fsync` is the flush method because
/// tmpfs has no `O_DIRECT`, the default since 8.4.
pub fn mysql() -> ContainerRequest<Mysql> {
    ContainerRequest::from(Mysql::default())
        .with_tag(mysql_tag())
        .with_mount(Mount::tmpfs_mount("/var/lib/mysql"))
        .with_cmd([
            "--innodb-flush-method=fsync",
            "--innodb-flush-log-at-trx-commit=0",
            "--skip-log-bin",
        ])
        .with_startup_timeout(Duration::from_secs(180))
}

/// A single-node `KRaft` Kafka container request on the pinned tag, its
/// plaintext listener on `testcontainers_modules::kafka::apache::KAFKA_PORT`.
///
/// Set up for tests that own their topics: topics are never auto-created, the
/// broker checks retention every second, and the transaction state log and
/// offsets topic need one replica, so transactional producers and consumer
/// groups work on one broker.
pub fn kafka() -> ContainerRequest<Kafka> {
    ContainerRequest::from(Kafka::default().with_jvm_image())
        .with_tag(kafka_tag())
        .with_env_var("KAFKA_NODE_ID", "1")
        .with_env_var("KAFKA_AUTO_CREATE_TOPICS_ENABLE", "false")
        .with_env_var("KAFKA_LOG_RETENTION_CHECK_INTERVAL_MS", "1000")
        .with_env_var("KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR", "1")
        .with_env_var("KAFKA_TRANSACTION_STATE_LOG_MIN_ISR", "1")
        .with_env_var("KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR", "1")
}

/// A `Redis` container request on the pinned tag.
pub fn redis() -> ContainerRequest<Redis> {
    ContainerRequest::from(Redis::default()).with_tag(redis_tag())
}

/// A privileged single-node k3s container request on the pinned tag.
///
/// k3s writes its kubeconfig into `conf_dir`, from which
/// `K3s::read_kube_config` reads it back. The mount is an image-level setting,
/// so it is applied here, before the tag override turns the image into a
/// `ContainerRequest`. k3s runs a full control plane, which needs a privileged
/// container in the host user namespace.
pub fn k3s(conf_dir: impl AsRef<Path>) -> ContainerRequest<K3s> {
    ContainerRequest::from(K3s::default().with_conf_mount(conf_dir))
        .with_tag(k3s_tag())
        .with_privileged(true)
        .with_userns_mode("host")
}

/// A `TimescaleDB` image on the pinned tag.
///
/// Unlike [`postgres()`] and [`mysql()`] there is no image module for this
/// one, so the caller still supplies the wait strategy and environment.
pub fn timescaledb() -> GenericImage {
    // Both parameters share one generic type, so the name is owned too.
    GenericImage::new(TIMESCALEDB_IMAGE.to_owned(), timescaledb_tag())
}

/// A `MariaDB` image on the pinned tag. Same caveat as [`timescaledb()`].
pub fn mariadb() -> GenericImage {
    GenericImage::new(MARIADB_IMAGE.to_owned(), mariadb_tag())
}

/// A `ClickHouse` image on the pinned tag. Same caveat as [`timescaledb()`]:
/// the caller supplies the wait strategy and environment.
///
/// This image writes its server log to files under `/var/log/clickhouse-server`
/// rather than stdout/stderr, so a `message_on_stdout` wait strategy can only
/// ever time out. Callers pair this with `WaitFor::Nothing` and poll
/// `SELECT 1` over the mapped `HTTP` port instead.
pub fn clickhouse() -> GenericImage {
    GenericImage::new(CLICKHOUSE_IMAGE.to_owned(), clickhouse_tag())
}

/// A `Vault` server image on the pinned tag. Same caveat as [`timescaledb()`]:
/// the caller supplies the exposed port, wait strategy, environment and command
/// (`server -dev` for a throwaway dev server).
///
/// The `Docker` suites of the `Vault` plugin start it, and the CI lane
/// `credstore-vault` runs them on the pinned image. `GEARS_TEST_VAULT_IMAGE`
/// and `GEARS_TEST_VAULT_TAG` let a person qualify another `Vault` release or
/// `OpenBao` (`GEARS_TEST_VAULT_IMAGE=openbao/openbao`) by hand.
pub fn vault() -> GenericImage {
    GenericImage::new(vault_image(), vault_tag())
}

/// Whether an unavailable `PostgreSQL` 19 beta image must fail the run rather
/// than skip it.
///
/// Off by default: the beta tags can disappear from Docker Hub, and `CI` does
/// not set it (gears-rust #5343). Set `GEARS_TEST_PG_GRAPH_REQUIRED=1` for a
/// run that must exercise the `SQL/PGQ` suite.
#[must_use]
pub fn graph_lane_required() -> bool {
    flag_from(env_override(ENV_GRAPH_LANE_REQUIRED))
}

/// Truthiness rule behind [`graph_lane_required()`].
///
/// Unset, empty and the usual falsy spellings all mean "off". Reading
/// `GEARS_TEST_PG_GRAPH_REQUIRED=false` as *on* would invert the documented
/// default, so the negatives are matched explicitly rather than by "anything
/// that is not `0`".
fn flag_from(value: Option<String>) -> bool {
    value.is_some_and(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "off" | "no"
        )
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use serial_test::serial;
    use testcontainers::Image;

    // Tests that read or write `GEARS_TEST_*` are `#[serial]`: `temp_env`
    // mutates real process environment, which is shared by every test thread
    // in this binary, so running them concurrently makes the tag a race.

    /// Canary, not a preference: it asserts what `testcontainers-modules`
    /// currently defaults to, which is exactly what this crate exists to stop
    /// anyone from inheriting silently.
    ///
    /// If this fails, the dependency changed its built-in tags. That is not a
    /// reason to update the literals below and move on — re-read
    /// <https://github.com/constructorfabric/gears-rust/issues/4616>, check
    /// whether the new upstream default is above or below our floor, and
    /// decide deliberately.
    #[test]
    fn upstream_defaults_are_still_the_eol_images_we_override() {
        assert_eq!(
            Postgres::default().tag(),
            "11-alpine",
            "testcontainers-modules changed its default Postgres tag"
        );
        assert_eq!(
            Mysql::default().tag(),
            "8.1",
            "testcontainers-modules changed its default MySQL tag"
        );
        assert_eq!(
            Redis::default().tag(),
            "5.0",
            "testcontainers-modules changed its default Redis tag"
        );
    }

    /// The pins themselves, as literals.
    ///
    /// Asserting a helper against its own constant proves only that the value
    /// was copied, so the value has to be nailed down somewhere. Changing a
    /// database version is then a two-line diff — the constant and this test —
    /// which is the review signal the crate is for.
    #[test]
    fn the_pinned_tags_are_the_values_we_reviewed() {
        assert_eq!(POSTGRES_TAG, "18-alpine");
        assert_eq!(POSTGRES_GRAPH_TAG, "19beta3-alpine");
        assert_eq!(MYSQL_TAG, "9.7");
        assert_eq!(TIMESCALEDB_IMAGE, "timescale/timescaledb");
        assert_eq!(TIMESCALEDB_TAG, "2.29.2-pg18");
        assert_eq!(MARIADB_IMAGE, "mariadb");
        assert_eq!(MARIADB_TAG, "11.8");
        assert_eq!(CLICKHOUSE_IMAGE, "clickhouse/clickhouse-server");
        assert_eq!(CLICKHOUSE_TAG, "25.6");
        assert_eq!(REDIS_TAG, "8.12-alpine");
        assert_eq!(KAFKA_TAG, "4.3.1");
        assert_eq!(K3S_TAG, "v1.37.1-k3s1");
        assert_eq!(NETSHOOT_IMAGE, "nicolaka/netshoot");
        assert_eq!(
            NETSHOOT_TAG,
            "v0.16@sha256:b09d9b21381f47a79b3cbcb30da25266dc17186ea00ae65e99fdc51396f48e70"
        );
        assert_eq!(VAULT_IMAGE, "hashicorp/vault");
        assert_eq!(VAULT_TAG, "2.1.1");
    }

    /// Known floating-alias words. Checked per component (split on `-`/`_`),
    /// not as a whole-string match: `MariaDB` actually publishes `lts-noble`,
    /// which a whole-string check would miss entirely.
    const FLOATING_ALIAS_WORDS: [&str; 4] = ["latest", "lts", "stable", "edge"];

    fn is_floating_alias(tag: &str) -> bool {
        tag.split(['-', '_'])
            .any(|part| FLOATING_ALIAS_WORDS.contains(&part.to_lowercase().as_str()))
    }

    /// No constant may carry a floating alias: the whole point is that a
    /// version change is visible in a diff.
    #[test]
    fn no_pin_is_a_floating_alias() {
        for tag in [
            POSTGRES_TAG,
            POSTGRES_GRAPH_TAG,
            MYSQL_TAG,
            TIMESCALEDB_TAG,
            MARIADB_TAG,
            CLICKHOUSE_TAG,
            REDIS_TAG,
            KAFKA_TAG,
            K3S_TAG,
            NETSHOOT_TAG,
            VAULT_TAG,
        ] {
            assert!(
                !is_floating_alias(tag),
                "{tag} is a floating alias, not a pin"
            );
        }
    }

    /// Component-wise, not substring: a real version segment that merely
    /// contains an alias word as a substring (`stablefoo`) must not be
    /// flagged, only a standalone `-`/`_`-separated alias component.
    #[test]
    fn floating_alias_check_is_component_wise_not_substring() {
        for tag in ["lts-noble", "latest-pg18", "LTS-noble", "edge_alpine"] {
            assert!(
                is_floating_alias(tag),
                "{tag} should be flagged as a floating alias"
            );
        }
        for tag in [
            "18-alpine",
            "19beta3-alpine",
            "9.7",
            "2.29.2-pg18",
            "11.8",
            "25.6",
            "8-alpine",
            "2.1.1",
            "stablefoo",
        ] {
            assert!(!is_floating_alias(tag), "{tag} should not be flagged");
        }
    }

    /// The env-var names are a published contract — module docs,
    /// `docs/toolkit_unified_system/15_testing_and_ci.md` and CI invocations all spell them
    /// out. A rename that compiles would leave every one of those silently ignored.
    #[test]
    fn env_var_names_match_the_documented_contract() {
        assert_eq!(ENV_POSTGRES_TAG, "GEARS_TEST_PG_TAG");
        assert_eq!(ENV_POSTGRES_GRAPH_TAG, "GEARS_TEST_PG_GRAPH_TAG");
        assert_eq!(ENV_MYSQL_TAG, "GEARS_TEST_MYSQL_TAG");
        assert_eq!(ENV_TIMESCALEDB_TAG, "GEARS_TEST_TIMESCALEDB_TAG");
        assert_eq!(ENV_MARIADB_TAG, "GEARS_TEST_MARIADB_TAG");
        assert_eq!(ENV_CLICKHOUSE_TAG, "GEARS_TEST_CLICKHOUSE_TAG");
        assert_eq!(ENV_REDIS_TAG, "GEARS_TEST_REDIS_TAG");
        assert_eq!(ENV_KAFKA_TAG, "GEARS_TEST_KAFKA_TAG");
        assert_eq!(ENV_VAULT_IMAGE, "GEARS_TEST_VAULT_IMAGE");
        assert_eq!(ENV_VAULT_TAG, "GEARS_TEST_VAULT_TAG");
        assert_eq!(ENV_K3S_TAG, "GEARS_TEST_K3S_TAG");
        assert_eq!(ENV_K3S_TAG_LEGACY, "K8S_PLUGIN_K3S_TAG");
        assert_eq!(ENV_GRAPH_LANE_REQUIRED, "GEARS_TEST_PG_GRAPH_REQUIRED");
    }

    /// Each accessor must consult *its own* variable. Swapping two of them
    /// inside the accessor bodies compiles and would otherwise stay green.
    #[test]
    #[serial]
    fn each_accessor_reads_its_own_variable() {
        /// (environment variable, accessor it must reach, constant it falls back to)
        type AccessorCase = (&'static str, fn() -> String, &'static str);

        let cases: [AccessorCase; 11] = [
            (ENV_POSTGRES_TAG, postgres_tag, POSTGRES_TAG),
            (
                ENV_POSTGRES_GRAPH_TAG,
                postgres_graph_tag,
                POSTGRES_GRAPH_TAG,
            ),
            (ENV_MYSQL_TAG, mysql_tag, MYSQL_TAG),
            (ENV_TIMESCALEDB_TAG, timescaledb_tag, TIMESCALEDB_TAG),
            (ENV_MARIADB_TAG, mariadb_tag, MARIADB_TAG),
            (ENV_CLICKHOUSE_TAG, clickhouse_tag, CLICKHOUSE_TAG),
            (ENV_REDIS_TAG, redis_tag, REDIS_TAG),
            (ENV_KAFKA_TAG, kafka_tag, KAFKA_TAG),
            (ENV_VAULT_IMAGE, vault_image, VAULT_IMAGE),
            (ENV_VAULT_TAG, vault_tag, VAULT_TAG),
            (ENV_K3S_TAG, k3s_tag, K3S_TAG),
        ];
        // The legacy k3s variable would otherwise leak into the "unset" case.
        temp_env::with_var(ENV_K3S_TAG_LEGACY, None::<&str>, || {
            for (var, accessor, default) in cases {
                temp_env::with_var(var, Some("sentinel-value"), || {
                    assert_eq!(
                        accessor(),
                        "sentinel-value",
                        "{var} did not reach its accessor"
                    );
                });
                temp_env::with_var(var, None::<&str>, || {
                    assert_eq!(accessor(), default, "{var} unset should yield the constant");
                });
            }
        });
    }

    /// `K8S_PLUGIN_K3S_TAG` keeps working for existing setups, but the new
    /// name wins when both are set, and an empty value is ignored as for the
    /// other overrides.
    #[test]
    #[serial]
    fn k3s_tag_falls_back_to_the_legacy_variable() {
        temp_env::with_vars(
            [
                (ENV_K3S_TAG, None),
                (ENV_K3S_TAG_LEGACY, Some("legacy-tag")),
            ],
            || assert_eq!(k3s_tag(), "legacy-tag"),
        );
        temp_env::with_vars(
            [
                (ENV_K3S_TAG, Some("new-tag")),
                (ENV_K3S_TAG_LEGACY, Some("legacy-tag")),
            ],
            || assert_eq!(k3s_tag(), "new-tag"),
        );
        temp_env::with_vars(
            [
                (ENV_K3S_TAG, Some("")),
                (ENV_K3S_TAG_LEGACY, Some("legacy-tag")),
            ],
            || assert_eq!(k3s_tag(), "legacy-tag"),
        );
        temp_env::with_vars(
            [(ENV_K3S_TAG, None), (ENV_K3S_TAG_LEGACY, Some(""))],
            || assert_eq!(k3s_tag(), K3S_TAG),
        );
    }

    /// Resolved accessors, not constants: asserting against `POSTGRES_TAG`
    /// here would make the suite fail under the crate's own documented
    /// overrides (`GEARS_TEST_PG_TAG=16-alpine`), which CI runs as a matrix.
    #[test]
    #[serial]
    fn helpers_carry_the_resolved_tags() {
        assert_eq!(
            postgres().descriptor(),
            format!("postgres:{}", postgres_tag())
        );
        assert_eq!(
            postgres_graph().descriptor(),
            format!("postgres:{}", postgres_graph_tag())
        );
        assert_eq!(mysql().descriptor(), format!("mysql:{}", mysql_tag()));
        assert_eq!(redis().descriptor(), format!("redis:{}", redis_tag()));
        assert_eq!(
            kafka().descriptor(),
            format!("apache/kafka:{}", kafka_tag())
        );
        assert_eq!(
            k3s(std::env::temp_dir()).descriptor(),
            format!("rancher/k3s:{}", k3s_tag())
        );
        assert_eq!(
            postgres_named("cluster_test").descriptor(),
            format!("postgres:{}", postgres_tag())
        );
    }

    /// The invariant the crate exists for: a helper must never inherit the
    /// upstream default. Guards the case `helpers_carry_the_resolved_tags`
    /// cannot — deleting `.with_tag(...)` from a helper.
    #[test]
    #[serial]
    fn helpers_apply_a_tag_rather_than_inheriting_the_upstream_default() {
        temp_env::with_var(ENV_POSTGRES_TAG, Some("tag-under-test"), || {
            assert_eq!(postgres().descriptor(), "postgres:tag-under-test");
            assert_eq!(postgres_named("db").descriptor(), "postgres:tag-under-test");
        });
        temp_env::with_var(ENV_MYSQL_TAG, Some("tag-under-test"), || {
            assert_eq!(mysql().descriptor(), "mysql:tag-under-test");
        });
        temp_env::with_var(ENV_REDIS_TAG, Some("tag-under-test"), || {
            assert_eq!(redis().descriptor(), "redis:tag-under-test");
        });
        temp_env::with_var(ENV_KAFKA_TAG, Some("tag-under-test"), || {
            assert_eq!(kafka().descriptor(), "apache/kafka:tag-under-test");
        });
        temp_env::with_var(ENV_K3S_TAG, Some("tag-under-test"), || {
            assert_eq!(
                k3s(std::env::temp_dir()).descriptor(),
                "rancher/k3s:tag-under-test"
            );
        });
    }

    /// The pin is by digest, not only by tag, and an override replaces both.
    #[test]
    #[serial]
    fn netshoot_is_pinned_by_digest_and_overridable() {
        temp_env::with_var(ENV_NETSHOOT_TAG, None::<&str>, || {
            let image = netshoot_image();
            assert!(image.starts_with("nicolaka/netshoot:v"), "{image}");
            assert!(image.contains("@sha256:"), "{image}");
        });
        temp_env::with_var(ENV_NETSHOOT_TAG, Some("tag-under-test"), || {
            assert_eq!(netshoot_image(), "nicolaka/netshoot:tag-under-test");
        });
    }

    #[test]
    #[serial]
    fn generic_images_carry_the_resolved_tags() {
        assert_eq!(timescaledb().name(), TIMESCALEDB_IMAGE);
        assert_eq!(timescaledb().tag(), timescaledb_tag());
        assert_eq!(mariadb().name(), MARIADB_IMAGE);
        assert_eq!(mariadb().tag(), mariadb_tag());
        assert_eq!(clickhouse().name(), CLICKHOUSE_IMAGE);
        assert_eq!(clickhouse().tag(), clickhouse_tag());
        assert_eq!(vault().name(), vault_image());
        assert_eq!(vault().tag(), vault_tag());
    }

    /// The broker settings the event-broker Kafka tests rely on: a topic a
    /// test did not create must not appear, retention must act within
    /// seconds, and one broker must host the transaction state log.
    #[test]
    fn kafka_is_configured_for_tests_that_own_their_topics() {
        let request = kafka();
        let env: std::collections::BTreeMap<String, String> = request
            .env_vars()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .filter(|(name, _)| {
                [
                    "KAFKA_NODE_ID",
                    "KAFKA_AUTO_CREATE_TOPICS_ENABLE",
                    "KAFKA_LOG_RETENTION_CHECK_INTERVAL_MS",
                    "KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR",
                    "KAFKA_TRANSACTION_STATE_LOG_MIN_ISR",
                    "KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR",
                ]
                .contains(&name.as_str())
            })
            .collect();
        assert_eq!(
            env,
            [
                ("KAFKA_AUTO_CREATE_TOPICS_ENABLE", "false"),
                ("KAFKA_LOG_RETENTION_CHECK_INTERVAL_MS", "1000"),
                ("KAFKA_NODE_ID", "1"),
                ("KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR", "1"),
                ("KAFKA_TRANSACTION_STATE_LOG_MIN_ISR", "1"),
                ("KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR", "1"),
            ]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
        );
    }

    /// `postgres_tagged` exists so a higher local floor does not cost the
    /// suite its place in the CI version matrix.
    #[test]
    #[serial]
    fn a_local_floor_still_yields_to_the_override() {
        temp_env::with_var(ENV_POSTGRES_TAG, None::<&str>, || {
            assert_eq!(
                postgres_tagged("16-alpine").descriptor(),
                "postgres:16-alpine"
            );
        });
        temp_env::with_var(ENV_POSTGRES_TAG, Some("18-alpine"), || {
            assert_eq!(
                postgres_tagged("16-alpine").descriptor(),
                "postgres:18-alpine"
            );
        });
    }

    #[test]
    fn an_override_wins_over_the_constant() {
        assert_eq!(
            tag_from(Some("16-alpine".to_owned()), POSTGRES_TAG),
            "16-alpine"
        );
    }

    #[test]
    #[serial]
    fn an_unset_or_empty_override_falls_back_to_the_constant() {
        assert_eq!(tag_from(None, POSTGRES_TAG), POSTGRES_TAG);
        temp_env::with_var(ENV_POSTGRES_TAG, Some(""), || {
            assert_eq!(postgres_tag(), POSTGRES_TAG);
        });
    }

    #[test]
    fn graph_lane_flag_is_off_unless_explicitly_set() {
        for off in ["", "0", "false", "False", "off", "no", "  false  "] {
            assert!(!flag_from(Some(off.to_owned())), "{off:?} should be off");
        }
        assert!(!flag_from(None));
        for on in ["1", "true", "yes"] {
            assert!(flag_from(Some(on.to_owned())), "{on:?} should be on");
        }
    }

    #[test]
    #[serial]
    fn graph_lane_required_reads_its_variable() {
        temp_env::with_var(ENV_GRAPH_LANE_REQUIRED, Some("1"), || {
            assert!(graph_lane_required());
        });
        temp_env::with_var(ENV_GRAPH_LANE_REQUIRED, Some("false"), || {
            assert!(!graph_lane_required());
        });
        temp_env::with_var(ENV_GRAPH_LANE_REQUIRED, None::<&str>, || {
            assert!(!graph_lane_required());
        });
    }

    /// Asserts the Python `E2E` sidecar module binds each `name` to the
    /// `value` this crate pins it to, spelled as a module-level assignment.
    ///
    /// `drift_consequence` completes the sentence "…would run different ___",
    /// so a failure says what actually breaks rather than only what differs.
    fn assert_sidecar_pins(bindings: &[(&str, &str)], drift_consequence: &str) {
        let sidecars = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../testing/e2e/lib/sidecars.py"
        );
        let Ok(source) = std::fs::read_to_string(sidecars) else {
            panic!("cannot read {sidecars}; update this test if the file moved");
        };
        for (name, value) in bindings {
            let expected = format!("{name} = \"{value}\"");
            assert!(
                source.contains(&expected),
                "testing/e2e/lib/sidecars.py does not define `{expected}`; \
                 the E2E lane and the Rust plugin tests would run different \
                 {drift_consequence}"
            );
        }
    }

    /// The `TimescaleDB` image is pinned twice — here and in the Python `E2E`
    /// sidecar — so the comments that point at each other are backed by a
    /// check. A skew validates plugin migrations against a different
    /// `PostgreSQL` major than `E2E` actually runs.
    ///
    /// Three assertions, not one: the repo and the default tag catch a drifted
    /// pin, and the environment variable catches the subtler failure — a Python
    /// lane that stops reading the override and so silently ignores a CI
    /// version matrix while the Rust fixtures follow it.
    #[test]
    fn e2e_sidecar_pins_the_same_timescaledb_image() {
        assert_sidecar_pins(
            &[
                ("TIMESCALEDB_IMAGE", TIMESCALEDB_IMAGE),
                ("TIMESCALEDB_TAG", TIMESCALEDB_TAG),
                ("ENV_TIMESCALEDB_TAG", ENV_TIMESCALEDB_TAG),
            ],
            "PostgreSQL majors",
        );
    }

    /// Same contract for the plain `PostgreSQL` image the Rust integration
    /// suites run (`postgres()`): a self-managed `PostgreSQL` E2E
    /// lane must exercise the same major, or its migrations and role grants are
    /// validated against one server and run against another.
    #[test]
    fn e2e_sidecar_pins_the_same_postgres_image() {
        assert_sidecar_pins(
            &[
                ("POSTGRES_IMAGE", "postgres"),
                ("POSTGRES_TAG", POSTGRES_TAG),
                ("ENV_POSTGRES_TAG", ENV_POSTGRES_TAG),
            ],
            "PostgreSQL majors",
        );
    }

    /// Same contract as `e2e_sidecar_pins_the_same_timescaledb_image`, for
    /// `ClickHouse`. Until this existed the two lanes were kept together by a
    /// comment in each file and nothing else; a skew validates the plugin's
    /// schema `DDL` against a different `ClickHouse` version than `E2E` runs.
    #[test]
    fn e2e_sidecar_pins_the_same_clickhouse_image() {
        assert_sidecar_pins(
            &[
                ("CLICKHOUSE_IMAGE", CLICKHOUSE_IMAGE),
                ("CLICKHOUSE_TAG", CLICKHOUSE_TAG),
                ("ENV_CLICKHOUSE_TAG", ENV_CLICKHOUSE_TAG),
            ],
            "ClickHouse versions",
        );
    }
}
