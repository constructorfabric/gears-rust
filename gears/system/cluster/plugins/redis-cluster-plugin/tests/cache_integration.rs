//! Layer 3 — cache integration scenarios (docs/TESTING.md §4.2), `RD-CACHE-001`
//! through `RD-CACHE-020`.
//!
//! These mirror the Layer 2 conformance scenarios but assert on the **actual
//! Redis keyspace** rather than only through the backend trait. That is the whole
//! reason they exist alongside L2: conformance pins the contract, and these pin
//! the encoding and the command choices the contract does not constrain. A future
//! re-encoding of a cache entry, or a `scan_prefix` quietly reaching for `KEYS`,
//! passes every conformance scenario and fails here.
//!
//! Each scenario starts its own container. That is more Docker than sharing one,
//! and it buys the thing sharing cannot: no scenario can be affected by a key,
//! a subscription, or a server setting another left behind — and several of these
//! read server-wide counters (`INFO commandstats`) where another scenario's
//! traffic would be indistinguishable from this one's.

#![cfg(feature = "integration")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests: a setup failure IS the test failure"
)]

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use cluster_sdk::cache::{PutRequest, Ttl};
use cluster_sdk::{ClusterCacheBackend, ClusterError, ProviderErrorKind};
use fred::interfaces::{
    ClientLike, ConfigInterface, HashesInterface, KeysInterface, LuaInterface, ServerInterface,
};
use fred::types::{ClusterHash, CustomCommand, Value};
use redis_cluster_plugin::{RedisClusterHandle, RedisClusterPlugin, ScriptSpec, load_catalog};
use serde_json::json;

/// The value every scenario writes when the bytes themselves do not matter.
const VALUE: &[u8] = b"v1";

/// Starts a plugin over a stock container and hands back the pieces every
/// scenario needs: the container (which must outlive the test), the plugin
/// handle, the cache, and a raw client for keyspace assertions.
///
/// The handle is returned rather than the cache alone because **every scenario
/// must `stop()` it**: `RedisClusterHandle` panics on drop without `stop()` in a
/// debug build (ADR-006), which is what `cargo test` produces.
async fn fixture(
    overrides: serde_json::Value,
) -> (
    testcontainers::ContainerAsync<testcontainers_modules::redis::Redis>,
    RedisClusterHandle,
    Arc<dyn ClusterCacheBackend>,
    fred::clients::Client,
    String,
) {
    let (container, config) = common::start_redis_with(overrides).await;
    let url = config.url.clone();
    let key_prefix = config.key_prefix.clone();
    let database = config.database;
    let handle = RedisClusterPlugin::builder(config)
        .build_and_start()
        .await
        .expect("the plugin starts against the test container");
    let cache = handle.cache();
    let raw = common::raw_client_on(&url, database).await;
    (container, handle, cache, raw, key_prefix)
}

/// The Redis key the plugin stores `key` under — `<prefix>:c:<key>` (DESIGN.md
/// §2.1).
///
/// Spelled out here rather than taken from the plugin so the test states the wire
/// format independently: reading it back through `RedisCache::entry_key` would
/// make `RD-CACHE-001` agree with whatever the plugin currently does, which is
/// the opposite of what a wire-format assertion is for.
fn entry_key(prefix: &str, key: &str) -> String {
    format!("{prefix}:c:{key}")
}

/// `RD-CACHE-001` — a `put`/`get` round-trip, and the stored key really is a hash
/// with exactly the fields `v` and `ver`.
///
/// The keyspace half is the point. DESIGN.md §2.2 specifies a two-field hash, and
/// every mutation script writes both fields together; asserting the shape *at the
/// server* means a future re-encoding (a serialized struct in a string key, a
/// third field) is a test failure rather than a silent wire change that only
/// breaks a mixed-version fleet.
#[tokio::test]
async fn rd_cache_001_put_get_round_trip_stores_a_two_field_hash() {
    let (_container, handle, cache, raw, prefix) = fixture(json!({})).await;

    cache
        .put(PutRequest {
            key: "alpha",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("put succeeds");
    let read = cache
        .get("alpha")
        .await
        .expect("get succeeds")
        .expect("the entry just written is present");
    assert_eq!(read.value, VALUE, "the value must round-trip unchanged");
    assert_eq!(
        read.version, 1,
        "the first write to a fresh key is version 1"
    );

    let stored: HashMap<String, String> = raw
        .hgetall(entry_key(&prefix, "alpha"))
        .await
        .expect("HGETALL on the entry key succeeds");
    let mut fields: Vec<&str> = stored.keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        vec!["v", "ver"],
        "DESIGN.md sec 2.2's encoding is a hash with exactly `v` and `ver`; found {fields:?}"
    );
    assert_eq!(stored.get("v").map(String::as_str), Some("v1"));

    handle.stop().await;
}

/// `RD-CACHE-002` — versions increment by exactly 1 per write, `put_if_absent`
/// creates at 1, and the server agrees with what the plugin reported.
///
/// Reading `ver` straight out of Redis is what makes this more than a restatement
/// of the conformance scenario: a plugin that kept its own counter and never wrote
/// it, or wrote it as a different type, would satisfy the trait and fail here.
#[tokio::test]
async fn rd_cache_002_versions_increment_by_one_and_the_server_agrees() {
    let (_container, handle, cache, raw, prefix) = fixture(json!({})).await;

    let created = cache
        .put_if_absent(PutRequest {
            key: "beta",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("put_if_absent succeeds")
        .expect("an absent key is created");
    assert_eq!(created.version, 1, "a created entry starts at version 1");

    let mut previous = created.version;
    for expected in 2..=5_u64 {
        cache
            .put(PutRequest {
                key: "beta",
                value: VALUE,
                ttl: Ttl::Indefinite,
            })
            .await
            .expect("put succeeds");
        let entry = cache
            .get("beta")
            .await
            .expect("get succeeds")
            .expect("the entry just written is present");
        assert_eq!(
            entry.version,
            previous + 1,
            "each put must increment the version by exactly 1, not by an arbitrary amount"
        );
        assert_eq!(entry.version, expected);
        previous = entry.version;
    }

    let server_version: String = raw
        .hget(entry_key(&prefix, "beta"), "ver")
        .await
        .expect("HGET ver succeeds");
    assert_eq!(
        server_version,
        previous.to_string(),
        "the version the plugin reported must be the one stored in the hash"
    );

    handle.stop().await;
}

/// `RD-CACHE-003` — 20 concurrent writers CAS the same key from the same expected
/// version: exactly one wins and 19 get `CasConflict`, each carrying a populated
/// `current`.
///
/// The conflict payload is the half worth holding: DESIGN.md §4.1 has the CAS
/// script return the current entry on mismatch, so a loser learns the value it
/// lost to in the *same round trip* rather than needing a follow-up `get` that
/// could itself be stale. A plugin that reported a bare conflict would pass the
/// contract and cost every retrying caller an extra read.
#[tokio::test]
async fn rd_cache_003_concurrent_cas_has_exactly_one_winner() {
    let (_container, handle, cache, _raw, _prefix) = fixture(json!({ "pool_size": 8 })).await;

    cache
        .put(PutRequest {
            key: "gamma",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("the seed put succeeds");
    let base = cache
        .get("gamma")
        .await
        .expect("get succeeds")
        .expect("the seed entry is present");

    let mut tasks = Vec::new();
    for contender in 0..20_u32 {
        let cache = Arc::clone(&cache);
        let expected = base.version;
        tasks.push(tokio::spawn(async move {
            cache
                .compare_and_swap(
                    "gamma",
                    expected,
                    format!("writer-{contender}").as_bytes(),
                    Ttl::Indefinite,
                )
                .await
        }));
    }

    let mut winners = 0_u32;
    let mut conflicts = 0_u32;
    for task in tasks {
        match task.await.expect("no CAS task panics") {
            Ok(entry) => {
                winners += 1;
                assert_eq!(
                    entry.version,
                    base.version + 1,
                    "the winning CAS advances the version by one"
                );
            }
            Err(ClusterError::CasConflict { current, .. }) => {
                conflicts += 1;
                let current = current.expect(
                    "DESIGN.md sec 4.1 has the CAS script return the current entry on mismatch, so \
                     a loser must not have to issue a second read to learn what it lost to",
                );
                assert_eq!(
                    current.version,
                    base.version + 1,
                    "the conflict payload must carry the version that beat this writer"
                );
            }
            Err(other) => panic!("a losing CAS must be CasConflict, got {other:?}"),
        }
    }
    assert_eq!(
        winners, 1,
        "exactly one of 20 concurrent CAS writers may win"
    );
    assert_eq!(conflicts, 19, "the other 19 must all report CasConflict");

    handle.stop().await;
}

/// `RD-CACHE-004` — a TTL'd entry disappears on its own, with **no reaper running
/// anywhere**, and `PTTL` shows the TTL came from the request.
///
/// The sharpest statement of what native expiry buys (DESIGN.md §4.2): the
/// Postgres plugin needs a sweeper task per cache and a scenario like this has to
/// wait for a sweep tick. Here there is nothing in the plugin to be stalled,
/// because Redis is the only expiry mechanism. A regression that reintroduced a
/// reaper would still pass — but one that stopped setting `PX`, and leaned on a
/// reaper that does not exist, fails.
#[tokio::test]
async fn rd_cache_004_native_ttl_expires_with_no_reaper() {
    let (_container, handle, cache, raw, prefix) = fixture(json!({})).await;

    cache
        .put(PutRequest {
            key: "delta",
            value: VALUE,
            ttl: Ttl::Of(Duration::from_millis(500)),
        })
        .await
        .expect("put with a ttl succeeds");

    // The TTL is the request's, not something inherited from a previous write or
    // a server default.
    let pttl: i64 = raw
        .pttl(entry_key(&prefix, "delta"))
        .await
        .expect("PTTL succeeds");
    assert!(
        (1..=500).contains(&pttl),
        "PTTL must reflect the 500 ms the caller asked for, got {pttl}"
    );

    let gone = common::wait_until(
        Duration::from_secs(3),
        Duration::from_millis(50),
        async || matches!(cache.get("delta").await, Ok(None)),
    )
    .await;
    assert!(
        gone,
        "a lapsed entry must be absent from get with no reaper"
    );
    assert!(
        !cache.contains("delta").await.expect("contains succeeds"),
        "contains must agree with get about a lapsed entry"
    );

    handle.stop().await;
}

/// `RD-CACHE-005` — `compare_and_delete` survives a version reset.
///
/// The regression this guards is subtle and is recorded in memory as
/// `cluster-cache-version-reset-caveat`: deleting and recreating a key resets
/// `ver` to 1, so a version is **not** monotonic across re-creation the way a
/// Kubernetes `resourceVersion` is. Any release-if-still-mine primitive built on
/// versions would therefore let a stale holder delete a new holder's claim. The
/// SDK's answer is that `compare_and_delete` is *value*-guarded (DESIGN.md §2.3),
/// and this is the scenario that holds it.
#[tokio::test]
async fn rd_cache_005_compare_and_delete_survives_a_version_reset() {
    let (_container, handle, cache, _raw, _prefix) = fixture(json!({})).await;

    cache
        .put(PutRequest {
            key: "epsilon",
            value: b"first-holder",
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("the first holder writes its claim");
    assert!(
        cache.delete("epsilon").await.expect("delete succeeds"),
        "the key existed, so delete reports true"
    );
    cache
        .put(PutRequest {
            key: "epsilon",
            value: b"second-holder",
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("the second holder writes its claim");
    let recreated = cache
        .get("epsilon")
        .await
        .expect("get succeeds")
        .expect("the second holder's entry is present");
    assert_eq!(
        recreated.version, 1,
        "delete-and-recreate resets the version to 1 - this is the caveat the value guard exists \
         for, so if it ever stops being true this scenario should be revisited rather than fixed"
    );

    let deleted = cache
        .compare_and_delete("epsilon", b"first-holder")
        .await
        .expect("compare_and_delete succeeds");
    assert!(
        !deleted,
        "the first holder's stale value must not match, so nothing is deleted"
    );
    let survivor = cache
        .get("epsilon")
        .await
        .expect("get succeeds")
        .expect("the second holder's claim must still be present");
    assert_eq!(
        survivor.value, b"second-holder",
        "the new holder's claim must be intact after a stale compare_and_delete"
    );

    handle.stop().await;
}

/// `RD-CACHE-006` — `scan_prefix` returns consumer-facing keys, excludes lapsed
/// ones and foreign prefixes, and **never issues `KEYS`**.
///
/// Three properties in one scenario because they share a keyspace setup, and the
/// third is the one that matters operationally: `KEYS` on a shared production
/// Redis is O(N) over the whole keyspace and blocks the single-threaded server for
/// the duration, so it is an outage rather than a slow query (DESIGN.md §4.4).
/// `INFO commandstats` is the mechanical check — the same rule is enforced
/// statically in `src/static_analysis_tests.rs`, and both are worth having: the
/// static one covers code the tests never reach, this one covers a `KEYS` reaching
/// the server from anywhere at all, including from inside a Lua script.
///
/// The foreign-prefix half is why TESTING §3 calls prefix isolation the *fallback*
/// for conformance: a prefix bug is exactly what would let one deployment read
/// another's keyspace, so the scenario that looks for it must not itself depend on
/// prefixes being right.
#[tokio::test]
async fn rd_cache_006_scan_prefix_is_isolated_and_never_issues_keys() {
    let (_container, handle, cache, raw, _prefix) = fixture(json!({})).await;
    let baseline_keys = common::command_calls(&raw, "keys").await;

    for key in ["reports:a", "reports:b", "reports:c"] {
        cache
            .put(PutRequest {
                key,
                value: VALUE,
                ttl: Ttl::Indefinite,
            })
            .await
            .expect("put succeeds");
    }
    cache
        .put(PutRequest {
            key: "reports:doomed",
            value: VALUE,
            ttl: Ttl::Of(Duration::from_millis(300)),
        })
        .await
        .expect("put with a short ttl succeeds");
    cache
        .put(PutRequest {
            key: "invoices:a",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("put outside the scanned prefix succeeds");

    // A second plugin instance on the same database under a *different*
    // `key_prefix` — the isolation half. Its keys share the scanned consumer
    // prefix and must still be invisible, because the plugin prefix is what
    // separates two deployments sharing one Redis.
    let foreign_config =
        common::cluster_config_json(&raw_url(&raw), json!({ "key_prefix": "otherdeployment" }));
    let foreign = RedisClusterPlugin::builder(foreign_config)
        .build_and_start()
        .await
        .expect("a second instance under a different key_prefix starts");
    foreign
        .cache()
        .put(PutRequest {
            key: "reports:foreign",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("the foreign instance writes under its own prefix");

    // Waited on through `scan_prefix` itself rather than through `get`, and with a
    // generous budget. Two reasons, and the first is a correctness one: Redis
    // reaps a lapsed key either lazily on access or on its background cycle, so a
    // `get` that has returned `None` is not by itself proof that a `SCAN` no
    // longer lists it — waiting on one observation while asserting on another
    // leaves exactly that window open. The second is load: this is a precondition
    // rather than the property under test, and starving it on a busy host should
    // slow the scenario down, not fail it. (Observed once as a flake in a full
    // parallel run at a 3 s budget, while passing 6/6 in isolation.)
    let lapsed = common::wait_until(
        Duration::from_secs(15),
        Duration::from_millis(50),
        async || {
            cache
                .scan_prefix("reports:")
                .await
                .is_ok_and(|keys| !keys.iter().any(|key| key == "reports:doomed"))
        },
    )
    .await;
    assert!(lapsed, "the short-ttl key must lapse before the scan");

    let mut found = cache
        .scan_prefix("reports:")
        .await
        .expect("scan_prefix succeeds");
    found.sort();
    assert_eq!(
        found,
        vec![
            "reports:a".to_owned(),
            "reports:b".to_owned(),
            "reports:c".to_owned()
        ],
        "scan_prefix must return consumer keys with the plugin's own `<prefix>:c:` stripped, \
         excluding the lapsed key, the key outside the scanned prefix, and the other deployment's \
         key entirely"
    );

    assert_eq!(
        common::command_calls(&raw, "keys").await,
        baseline_keys,
        "scan_prefix must iterate with a SCAN cursor and never issue KEYS, which on a shared \
         production Redis is an outage rather than a slow query (DESIGN.md sec 4.4)"
    );
    let scans = common::command_calls(&raw, "scan").await;
    assert!(
        scans > 0,
        "and it must actually have scanned - a scan_prefix that issued neither KEYS nor SCAN would \
         satisfy the assertion above vacuously"
    );

    foreign.stop().await;
    handle.stop().await;
}

/// `RD-CACHE-007` — `Ttl::Indefinite` **clears** an existing TTL rather than
/// preserving it.
///
/// The SDK's `Ttl` is two-valued with no "leave it alone" variant, so a write
/// always states the TTL. That makes this a contract property rather than a
/// preference: a plugin whose `put` script omitted the `PERSIST` branch would keep
/// the old deadline and silently expire an entry the caller asked to keep
/// forever — and `get` would agree with the caller right up until it didn't.
#[tokio::test]
async fn rd_cache_007_indefinite_clears_an_existing_ttl() {
    let (_container, handle, cache, raw, prefix) = fixture(json!({})).await;

    cache
        .put(PutRequest {
            key: "zeta",
            value: VALUE,
            ttl: Ttl::Of(Duration::from_secs(30)),
        })
        .await
        .expect("put with a ttl succeeds");
    let with_ttl: i64 = raw
        .pttl(entry_key(&prefix, "zeta"))
        .await
        .expect("PTTL succeeds");
    assert!(
        with_ttl > 0,
        "the first write sets a deadline, got {with_ttl}"
    );

    cache
        .put(PutRequest {
            key: "zeta",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("put with Indefinite succeeds");
    let persisted: i64 = raw
        .pttl(entry_key(&prefix, "zeta"))
        .await
        .expect("PTTL succeeds");
    assert_eq!(
        persisted, -1,
        "PTTL must report -1 (persistent), not the old deadline: `Ttl::Indefinite` states a TTL \
         rather than declining to"
    );

    handle.stop().await;
}

/// `RD-CACHE-008` — `put_if_absent` on a live entry does not overwrite it.
///
/// The contract leader election's `claim` rests on: a candidate that lost the race
/// must not clobber the winner's key. Asserting the stored value *and* version are
/// untouched is what distinguishes "returned None" from "returned None and wrote
/// anyway", which are indistinguishable from the return value alone.
#[tokio::test]
async fn rd_cache_008_put_if_absent_does_not_overwrite_a_live_entry() {
    let (_container, handle, cache, _raw, _prefix) = fixture(json!({})).await;

    let winner = cache
        .put_if_absent(PutRequest {
            key: "eta",
            value: b"winner",
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("the first put_if_absent succeeds")
        .expect("an absent key is created");

    let loser = cache
        .put_if_absent(PutRequest {
            key: "eta",
            value: b"loser",
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("the second put_if_absent succeeds as an operation");
    assert!(
        loser.is_none(),
        "put_if_absent on a live entry reports None rather than creating"
    );

    let stored = cache
        .get("eta")
        .await
        .expect("get succeeds")
        .expect("the winner's entry is present");
    assert_eq!(
        stored.value, b"winner",
        "the loser must not have overwritten the winner's value"
    );
    assert_eq!(
        stored.version, winner.version,
        "and must not have bumped the version either - a version change would tell every CAS \
         holder their claim was stale when it was not"
    );

    handle.stop().await;
}

/// `RD-CACHE-009` — a command against an unresponsive server is bounded
/// client-side.
///
/// The container is **paused**, not stopped: the socket stays open and nothing
/// answers, which is the failure mode a client-side timeout exists for — a closed
/// socket would fail fast on its own and prove nothing. DESIGN.md §12 records the
/// bound as a property of every command rather than of any one, since `fred`
/// enforces `default_command_timeout` on all of them, and it is what makes
/// `stop()` finite (`RD-LIFE-009`).
#[tokio::test]
async fn rd_cache_009_a_command_is_bounded_client_side() {
    let (container, handle, cache, _raw, _prefix) =
        fixture(json!({ "command_timeout_ms": 200 })).await;

    cache
        .put(PutRequest {
            key: "theta",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("a put against a live server succeeds");

    container.pause().await.expect("the container pauses");
    let started = std::time::Instant::now();
    let result = cache.get("theta").await;
    let elapsed = started.elapsed();
    // Unpause before asserting: a panic here would otherwise leave a paused
    // container for `stop()` to fight, and `stop()` runs on the unwind path.
    container.unpause().await.expect("the container unpauses");

    assert!(
        matches!(
            result,
            Err(ClusterError::Provider {
                kind: cluster_sdk::ProviderErrorKind::Timeout,
                ..
            })
        ),
        "a command against a paused server must surface as Provider {{ Timeout }}, got {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "the 200 ms client-side bound must hold - a caller cannot be left waiting on a server that \
         is not answering. Took {elapsed:?}"
    );

    handle.stop().await;
}

/// `RD-CACHE-010` — every script is dispatched with exactly one key at runtime.
///
/// The runtime half of DESIGN.md §6's Cluster-correctness invariant, whose
/// build-time half is `scripts.rs`'s `every_catalogued_script_declares_exactly_one_key`.
/// Both are needed and neither is redundant: the structural check reads the Lua
/// source and would miss a call site passing two keys to a one-key script, and
/// this one exercises the call sites but only over the scripts a scenario happens
/// to reach.
///
/// `CROSSSLOT` is the failure being made unreachable. A multi-key script whose
/// keys hash to different slots is rejected by Redis Cluster at runtime, so a
/// violation would surface only on a clustered deployment — which has no fixture, and
/// which is exactly why the invariant is worth holding on a single node where it
/// *cannot* fail on its own.
#[tokio::test]
async fn rd_cache_010_every_script_is_dispatched_with_one_key() {
    let (_container, handle, cache, raw, _prefix) = fixture(json!({})).await;
    let baseline_errors = common::command_calls(&raw, "eval").await;

    // Drive all five cache scripts: put, put_if_absent, cas, compare_and_delete,
    // delete. A `CROSSSLOT` or a wrong-arity dispatch would fail the operation
    // outright rather than merely mis-route it, so "every one of these succeeded"
    // is the assertion.
    cache
        .put_if_absent(PutRequest {
            key: "iota",
            value: b"one",
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("put_if_absent dispatches with one key")
        .expect("created");
    cache
        .put(PutRequest {
            key: "iota",
            value: b"two",
            ttl: Ttl::Of(Duration::from_secs(30)),
        })
        .await
        .expect("put dispatches with one key");
    let written = cache
        .get("iota")
        .await
        .expect("get succeeds")
        .expect("the entry just written is present");
    let swapped = cache
        .compare_and_swap("iota", written.version, b"three", Ttl::Indefinite)
        .await
        .expect("compare_and_swap dispatches with one key");
    assert!(
        !cache
            .compare_and_delete("iota", b"not-the-value")
            .await
            .expect("compare_and_delete dispatches with one key"),
        "a mismatched compare_and_delete is a no-op rather than an error"
    );
    assert!(
        cache
            .compare_and_delete("iota", b"three")
            .await
            .expect("compare_and_delete dispatches with one key"),
        "a matching compare_and_delete removes the entry"
    );
    assert_eq!(swapped.value, b"three");

    cache
        .put(PutRequest {
            key: "iota",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .expect("put succeeds");
    assert!(
        cache
            .delete("iota")
            .await
            .expect("delete dispatches with one key"),
        "delete removes the entry"
    );

    // No script needed the `EVAL` fallback: every dispatch found its SHA cached,
    // which is also the evidence that `SCRIPT LOAD` ran at startup as DESIGN.md
    // §3.2 step 3 specifies rather than each call re-sending its source.
    assert_eq!(
        common::command_calls(&raw, "eval").await,
        baseline_errors,
        "every script must dispatch via EVALSHA against the SHA loaded at startup; an EVAL here \
         means a NOSCRIPT recovery fired when nothing had flushed the cache"
    );
    assert!(
        common::command_calls(&raw, "evalsha").await > 0,
        "and EVALSHA must actually have been used - otherwise the assertion above is vacuous"
    );

    handle.stop().await;
}

/// The URL a raw client was built against, recovered from its own config so
/// `RD-CACHE-006` can start a second plugin instance against the same container
/// without the fixture having to thread the URL through every return type.
fn raw_url(client: &fred::clients::Client) -> String {
    use fred::interfaces::ClientLike;
    let server = client
        .client_config()
        .server
        .hosts()
        .first()
        .cloned()
        .expect("a centralized client has exactly one host");
    format!("redis://{}:{}", server.host, server.port)
}

/// `RD-CACHE-011` — each successful conditional write and its WAIT use the
/// same Redis socket, including a write performed by the NOSCRIPT fallback.
#[tokio::test]
async fn rd_cache_011_conditional_writes_wait_on_the_script_connection() {
    // WAIT 0 exposes the socket choice without making the fixture need a replica.
    let (_container, handle, cache, raw, _) =
        fixture(json!({ "pool_size": 4, "wait_replicas": 0 })).await;
    raw.config_set("slowlog-log-slower-than", 0)
        .await
        .expect("record every Redis command");

    let req = PutRequest {
        key: "waited",
        value: VALUE,
        ttl: Ttl::Indefinite,
    };
    cache.put_if_absent(req).await.unwrap().unwrap();
    // A conflicting write must not send WAIT.
    assert!(cache.put_if_absent(req).await.unwrap().is_none());
    cache
        .compare_and_swap("waited", 1, b"v2", Ttl::Indefinite)
        .await
        .unwrap();
    assert!(
        !cache
            .compare_and_delete("waited", b"conflict")
            .await
            .unwrap()
    );
    assert!(cache.compare_and_delete("waited", b"v2").await.unwrap());
    raw.script_flush(false).await.unwrap();
    cache
        .put_if_absent(PutRequest {
            key: "waited",
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .unwrap()
        .unwrap();
    cache
        .compare_and_swap_value("waited", VALUE, b"v3", Ttl::Indefinite)
        .await
        .unwrap();

    // SLOWLOG entries contain the peer address (including ephemeral port).
    let entries: Vec<Vec<Value>> = raw
        .custom(
            CustomCommand::new_static("SLOWLOG GET", ClusterHash::Random, false),
            vec![128],
        )
        .await
        .expect("read Redis command history");
    handle.stop().await;

    let mut last_script = None;
    let mut waited_scripts = Vec::new();
    for entry in entries.iter().rev() {
        let [_, _, _, Value::Array(args), peer, ..] = entry.as_slice() else {
            panic!("expected command arguments and a peer address in SLOWLOG: {entry:?}");
        };
        let command = args[0]
            .as_str()
            .expect("Redis command name")
            .to_ascii_uppercase();
        match command.as_str() {
            "EVALSHA" | "EVAL" => last_script = Some((command, peer)),
            "WAIT" => {
                let (script, script_peer) = last_script.take().expect("WAIT follows a script");
                assert!(peer.as_str().is_some_and(|peer| !peer.is_empty()));
                assert_eq!(
                    peer, script_peer,
                    "{script} and WAIT must use the same socket"
                );
                waited_scripts.push(script);
            }
            _ => {}
        }
    }
    assert_eq!(
        waited_scripts,
        ["EVALSHA", "EVALSHA", "EVALSHA", "EVAL", "EVAL"]
    );
}

/// RD-CACHE-012: explicit shard selection routes script commands and keyless
/// WAIT to the primary that owns the write's key.
#[tokio::test]
async fn rd_cache_012_conditional_writes_wait_on_the_key_primary() {
    use fred::types::config::{Options, Server};

    static PROBE: &[ScriptSpec] = &[ScriptSpec {
        name: "shard_probe",
        source: "return 'pinned script load'",
    }];

    let (_container, cluster_config, ports) = common::start_redis_cluster().await;
    let cluster = common::raw_client(&cluster_config.url).await;
    let mut primaries = Vec::new();
    for port in ports {
        primaries.push(common::raw_client(&format!("redis://127.0.0.1:{port}")).await);
    }

    let target = primaries.last().expect("the fixture has primaries");
    let target_host = target.client_config().server.hosts()[0].clone();
    let pinned = cluster.with_options(&Options {
        cluster_node: Some(Server::new("127.0.0.1", target_host.port)),
        ..Options::default()
    });
    let probe = load_catalog(&pinned, PROBE)
        .await
        .expect("SCRIPT LOAD works on a pinned client");
    let sha = probe.sha(PROBE[0].name).expect("the probe was loaded");
    for raw in &primaries {
        let exists: Vec<bool> = raw
            .script_exists(sha)
            .await
            .expect("inspect the script cache");
        assert_eq!(exists, [raw.id() == target.id()]);
    }

    let config = common::cluster_config_json(&cluster_config.url, json!({ "wait_replicas": 0 }));
    let handle = RedisClusterPlugin::builder(config)
        .build_and_start()
        .await
        .expect("the plugin starts against a 3-primary cluster");
    let cache = handle.cache();
    for raw in &primaries {
        raw.script_flush(false)
            .await
            .expect("cold script cache on each shard");
    }
    for index in 0..12 {
        let key = format!("cluster-wait:{index}");
        let req = PutRequest {
            key: &key,
            value: VALUE,
            ttl: Ttl::Indefinite,
        };
        assert!(cache.put_if_absent(req).await.unwrap().is_some());
        assert!(cache.put_if_absent(req).await.unwrap().is_none());
    }
    handle.stop().await;

    let mut writes = 0;
    for raw in &primaries {
        let fallbacks = common::command_calls(raw, "eval").await;
        assert_eq!(
            fallbacks, 1,
            "the first write on each primary loads the script"
        );
        let keys: u64 = raw.dbsize().await.expect("inspect the primary's key count");
        let waited = common::command_calls(raw, "wait").await;
        assert_eq!(keys, waited, "WAIT must stay on the written primary");
        writes += waited;
    }
    assert_eq!(writes, 12, "one WAIT for each successful write");
}

/// The conditional writes, each of which has to survive a slot move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConditionalWrite {
    PutIfAbsent,
    VersionCas,
    ValueCas,
    ValueCasBefore,
    CompareAndDelete,
}

impl ConditionalWrite {
    const ALL: [Self; 5] = [
        Self::PutIfAbsent,
        Self::VersionCas,
        Self::ValueCas,
        Self::ValueCasBefore,
        Self::CompareAndDelete,
    ];

    /// Runs the write and reports whether its condition held.
    ///
    /// The key is expected to be absent for a `PutIfAbsent` that should succeed,
    /// and to hold `VALUE` at version 1 otherwise.
    async fn run(
        self,
        cache: &dyn ClusterCacheBackend,
        key: &str,
        condition_holds: bool,
    ) -> Result<bool, ClusterError> {
        let ttl = Ttl::Indefinite;
        let expected: &[u8] = if condition_holds { VALUE } else { b"other" };
        let swapped = match self {
            Self::PutIfAbsent => {
                let value = VALUE;
                let created = cache.put_if_absent(PutRequest { key, value, ttl }).await?;
                return Ok(created.is_some());
            }
            Self::CompareAndDelete => return cache.compare_and_delete(key, expected).await,
            Self::VersionCas => {
                let version = if condition_holds { 1 } else { 99 };
                cache.compare_and_swap(key, version, b"v2", ttl).await
            }
            Self::ValueCas => {
                cache
                    .compare_and_swap_value(key, expected, b"v2", ttl)
                    .await
            }
            Self::ValueCasBefore => {
                cache
                    .compare_and_swap_value_before(key, expected, b"v2", ttl, u64::MAX)
                    .await
            }
        };
        match swapped {
            Ok(_) => Ok(true),
            Err(ClusterError::CasConflict { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

/// Starts a plugin over a fresh cluster, with one write client unless
/// `overrides` sets another `pool_size`.
async fn plugin_on_cluster(
    overrides: serde_json::Value,
) -> (
    testcontainers::ContainerAsync<testcontainers_modules::redis::Redis>,
    RedisClusterHandle,
    common::ClusterNodes,
    String,
) {
    let (container, config, ports) = common::start_redis_cluster().await;
    let nodes = common::ClusterNodes::connect(ports).await;
    let mut options = json!({ "pool_size": 1 });
    let extra = overrides.as_object().expect("overrides are an object");
    for (name, value) in extra {
        options[name] = value.clone();
    }
    let config = common::cluster_config_json(&config.url, options);
    let prefix = config.key_prefix.clone();
    let handle = RedisClusterPlugin::builder(config)
        .build_and_start()
        .await
        .expect("the plugin starts against the cluster");
    (container, handle, nodes, prefix)
}

/// What each node counted more than in `before`.
fn increase(before: &[u64], after: &[u64]) -> Vec<u64> {
    after
        .iter()
        .zip(before)
        .map(|(now, then)| now - then)
        .collect()
}

/// A per-node count that is `count` on `node` and zero elsewhere.
fn only_on(nodes: &common::ClusterNodes, node: usize, count: u64) -> Vec<u64> {
    let mut counts = vec![0; nodes.clients.len()];
    counts[node] = count;
    counts
}

/// The peer addresses of the last script and the last `WAIT` in a node's
/// SLOWLOG. The address includes the port, so it identifies one connection.
async fn script_and_wait_peers(raw: &fred::clients::Client) -> (Option<Value>, Option<Value>) {
    let entries: Vec<Vec<Value>> = raw
        .custom(
            CustomCommand::new_static("SLOWLOG GET", ClusterHash::Random, false),
            vec![128],
        )
        .await
        .expect("read Redis command history");
    // Newest first, so the first match is the latest call.
    let last = |names: &[&str]| {
        entries.iter().find_map(|entry| {
            let [_, _, _, Value::Array(args), peer, ..] = entry.as_slice() else {
                panic!("expected command arguments and a peer address in SLOWLOG: {entry:?}");
            };
            let name = args[0].as_str()?.to_ascii_uppercase();
            names.contains(&name.as_str()).then(|| peer.clone())
        })
    };
    (last(&["EVALSHA", "EVAL"]), last(&["WAIT"]))
}

/// `RD-CACHE-014` — a slot that moves after the client learned its owner does
/// not fail a conditional write. The old primary refuses the script, and the new
/// one runs it once and gets the `WAIT`.
///
/// Eight write clients, because each has its own slot map and only the one that
/// got the redirect refreshed its copy. A retry on another client would be
/// refused again, so the single refusal below also pins the client.
#[tokio::test]
async fn rd_cache_014_a_conditional_write_follows_a_moved_slot() {
    assert_writes_follow_a_moved_slot(true).await;
}

/// The other half of `RD-CACHE-014`: the same without `wait_replicas`.
#[tokio::test]
async fn rd_cache_014_a_conditional_write_follows_a_moved_slot_without_wait() {
    assert_writes_follow_a_moved_slot(false).await;
}

/// `wait_replicas` for a scenario that runs with and without `WAIT`.
fn wait_option(waits: bool) -> serde_json::Value {
    if waits { json!(0) } else { json!(null) }
}

#[expect(
    clippy::cognitive_complexity,
    reason = "one scenario read top to bottom; splitting it would hide the order of events"
)]
async fn assert_writes_follow_a_moved_slot(waits: bool) {
    let (_container, handle, nodes, prefix) =
        plugin_on_cluster(json!({ "wait_replicas": wait_option(waits), "pool_size": 8 })).await;
    let cache = handle.cache();
    for raw in &nodes.clients {
        raw.config_set("slowlog-log-slower-than", 0)
            .await
            .expect("record every Redis command");
    }

    for write in ConditionalWrite::ALL {
        for condition_holds in [true, false] {
            let key = format!("moved:{write:?}:{condition_holds}");
            let absent = write == ConditionalWrite::PutIfAbsent && condition_holds;
            if !absent {
                let (value, ttl) = (VALUE, Ttl::Indefinite);
                let key = key.as_str();
                cache.put(PutRequest { key, value, ttl }).await.unwrap();
            }
            let (slot, from) = nodes.owner(&entry_key(&prefix, &key)).await;
            let to = (from + 1) % nodes.clients.len();
            nodes.begin_move(slot, from, to).await;
            nodes.finish_move(slot, from, to).await;

            let rejected = nodes.stats("evalsha", "rejected_calls").await;
            let ran = nodes.scripts_run().await;
            let waited = nodes.stats("wait", "calls").await;
            let _: () = nodes.clients[to]
                .custom(
                    CustomCommand::new_static("SLOWLOG RESET", ClusterHash::Random, false),
                    Vec::<Value>::new(),
                )
                .await
                .unwrap();
            let applied = write
                .run(cache.as_ref(), &key, condition_holds)
                .await
                .unwrap_or_else(|err| panic!("{write:?} must follow the moved slot: {err}"));

            assert_eq!(applied, condition_holds, "{write:?}");
            let (script_peer, wait_peer) = script_and_wait_peers(&nodes.clients[to]).await;
            assert!(script_peer.is_some(), "{write:?}");
            assert_eq!(
                wait_peer,
                script_peer.filter(|_| condition_holds && waits),
                "{write:?}: WAIT uses the script's own connection"
            );
            assert_eq!(
                increase(&rejected, &nodes.stats("evalsha", "rejected_calls").await),
                only_on(&nodes, from, 1),
                "{write:?}: the stale route has to be hit, or this proves nothing"
            );
            assert_eq!(
                increase(&ran, &nodes.scripts_run().await),
                only_on(&nodes, to, 1),
                "{write:?}: one execution, on the new primary"
            );
            assert_eq!(
                increase(&waited, &nodes.stats("wait", "calls").await),
                only_on(&nodes, to, u64::from(condition_holds && waits)),
                "{write:?}: WAIT follows a write and nothing else"
            );
            let version = cache.get(&key).await.unwrap().map(|entry| entry.version);
            let expected = match (write, condition_holds) {
                (ConditionalWrite::CompareAndDelete, true) => None,
                (ConditionalWrite::PutIfAbsent, _) | (_, false) => Some(1),
                (_, true) => Some(2),
            };
            assert_eq!(version, expected, "{write:?}");
        }
    }
    handle.stop().await;
}

/// `RD-CACHE-015` — a write whose outcome is unknown is never sent again,
/// whether its reply timed out or its connection was cut.
#[tokio::test]
async fn rd_cache_015_an_ambiguous_conditional_write_is_not_replayed() {
    assert_ambiguous_write_is_not_replayed(true).await;
}

/// The other half of `RD-CACHE-015`: the same without `wait_replicas`.
#[tokio::test]
async fn rd_cache_015_an_ambiguous_conditional_write_is_not_replayed_without_wait() {
    assert_ambiguous_write_is_not_replayed(false).await;
}

#[expect(
    clippy::cognitive_complexity,
    reason = "one scenario read top to bottom; splitting it would hide the order of events"
)]
async fn assert_ambiguous_write_is_not_replayed(waits: bool) {
    let (_container, handle, nodes, prefix) = plugin_on_cluster(json!({
        "wait_replicas": wait_option(waits),
        "command_timeout_ms": 500,
    }))
    .await;
    let cache = handle.cache();
    let key = "ambiguous";
    let (value, ttl) = (VALUE, Ttl::Indefinite);
    cache.put(PutRequest { key, value, ttl }).await.unwrap();
    let (_, owner) = nodes.owner(&entry_key(&prefix, key)).await;
    let raw = &nodes.clients[owner];
    let command = |name| CustomCommand::new_static(name, ClusterHash::Random, false);
    let pause = || vec![Value::from(30_000), Value::from("WRITE")];
    // Loads the script on the owner. Cold, the held-back `EVALSHA` below would
    // answer `NOSCRIPT` instead of running.
    cache.compare_and_swap(key, 1, b"v2", ttl).await.unwrap();
    let waited = nodes.stats("wait", "calls").await;

    // Cut the connection while the server still holds the script back. The
    // script never runs, so any execution counted later would be a replay.
    let _: () = raw.custom(command("CLIENT PAUSE"), pause()).await.unwrap();
    let cut = tokio::spawn({
        let cache = cache.clone();
        async move { cache.compare_and_swap(key, 2, b"v3", ttl).await }
    });
    wait_for_paused_writes(raw, 1).await;
    let clients: String = raw
        .custom(command("CLIENT LIST"), Vec::<Value>::new())
        .await
        .unwrap();
    let field = |line: &str, name: &str| {
        line.split_whitespace()
            .find_map(|field| field.strip_prefix(name).map(str::to_owned))
    };
    let blocked = clients
        .lines()
        .find(|line| field(line, "flags=").is_some_and(|flags| flags.contains('b')))
        .and_then(|line| field(line, "id="))
        .expect("the held-back client is listed");
    let killed: i64 = raw
        .custom(command("CLIENT KILL"), vec!["ID".to_owned(), blocked])
        .await
        .unwrap();
    assert_eq!(killed, 1);
    assert!(matches!(
        cut.await.unwrap(),
        Err(ClusterError::Provider {
            kind: ProviderErrorKind::ConnectionLost,
            ..
        })
    ));
    let _: () = raw
        .custom(command("CLIENT UNPAUSE"), Vec::<Value>::new())
        .await
        .unwrap();
    // A conflict answer means the write client has reconnected and has sent
    // whatever it still had queued, so a replay would show by now.
    let recovered = common::wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        async || {
            matches!(
                cache.compare_and_swap(key, 99, b"probe", ttl).await,
                Err(ClusterError::CasConflict { .. })
            )
        },
    )
    .await;
    assert!(recovered, "the write client reconnects");
    let entry = cache.get(key).await.unwrap().expect("the entry is there");
    assert_eq!(entry.version, 2, "the cut write was replayed");

    // Now let the script run, but only after the caller gave up on it.
    let ran = nodes.scripts_run().await;
    let _: () = raw.custom(command("CLIENT PAUSE"), pause()).await.unwrap();
    assert!(matches!(
        cache.compare_and_swap(key, 2, b"v3", ttl).await,
        Err(ClusterError::Provider {
            kind: ProviderErrorKind::Timeout,
            ..
        })
    ));
    let _: () = raw
        .custom(command("CLIENT UNPAUSE"), Vec::<Value>::new())
        .await
        .unwrap();
    let released = common::wait_until(
        Duration::from_secs(5),
        Duration::from_millis(20),
        async || nodes.scripts_run().await != ran,
    )
    .await;
    assert!(released, "the held-back script runs");
    // Time for a second execution to show, if anything sent one.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        increase(&ran, &nodes.scripts_run().await),
        only_on(&nodes, owner, 1),
        "the held-back script runs once and nothing follows it"
    );
    let entry = cache.get(key).await.unwrap().expect("the entry is there");
    assert_eq!(entry.version, 3);
    assert_eq!(nodes.stats("wait", "calls").await, waited);
    handle.stop().await;
}

/// `RD-CACHE-016` — a write the replicas did not acknowledge is reported, not
/// repeated, even when it got there through a redirect.
#[tokio::test]
async fn rd_cache_016_a_failed_acknowledgement_does_not_repeat_the_write() {
    let (_container, handle, nodes, prefix) = plugin_on_cluster(json!({
        "wait_replicas": 1,
        "wait_timeout_ms": 100,
    }))
    .await;
    let cache = handle.cache();
    let key = "unacknowledged";
    let (value, ttl) = (VALUE, Ttl::Indefinite);
    cache.put(PutRequest { key, value, ttl }).await.unwrap();
    let (slot, from) = nodes.owner(&entry_key(&prefix, key)).await;
    let to = (from + 1) % nodes.clients.len();
    nodes.begin_move(slot, from, to).await;
    nodes.finish_move(slot, from, to).await;
    let ran = nodes.scripts_run().await;

    // The fixture has no replicas, so one acknowledgement can never arrive.
    let failed = cache.compare_and_swap(key, 1, b"v2", ttl).await;
    assert!(
        matches!(
            failed,
            Err(ClusterError::Provider {
                kind: ProviderErrorKind::ResourceExhausted,
                ..
            })
        ),
        "{failed:?}"
    );
    assert_eq!(
        increase(&ran, &nodes.scripts_run().await),
        only_on(&nodes, to, 1)
    );
    assert_eq!(nodes.stats("wait", "calls").await, only_on(&nodes, to, 1));
    let entry = cache.get(key).await.unwrap().expect("the entry is there");
    assert_eq!(entry.version, 2);
    handle.stop().await;
}

/// `RD-CACHE-017` — two nodes that each name the other as the owner use up the
/// attempt budget and nothing more.
#[tokio::test]
async fn rd_cache_017_a_redirect_loop_ends_at_the_attempt_budget() {
    let (container, handle, nodes, prefix) = plugin_on_cluster(json!({ "wait_replicas": 0 })).await;
    let cache = handle.cache();
    let key = "looped";
    let (slot, from) = nodes.owner(&entry_key(&prefix, key)).await;
    let to = (from + 1) % nodes.clients.len();
    // Only the current owner hears of the handover. `to` still sends clients
    // back to `from`, and gossip cannot settle it: no node claims the slot.
    nodes.assign_slot(from, slot, to).await;
    let ran = nodes.scripts_run().await;

    let (value, ttl) = (VALUE, Ttl::Indefinite);
    let started = std::time::Instant::now();
    let refused = cache.put_if_absent(PutRequest { key, value, ttl }).await;
    // The pauses add up to 300 ms. This is a smoke check, not proof of each
    // pause: the Redis calls count too, so slow replies could hide a missing one.
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
    assert!(
        matches!(
            &refused,
            Err(ClusterError::Provider {
                kind: ProviderErrorKind::ResourceExhausted,
                message,
            }) if message.contains("never executed")
        ),
        "{refused:?}"
    );
    let rejected = nodes.stats("evalsha", "rejected_calls").await;
    assert_eq!(rejected.iter().sum::<u64>(), 5, "{rejected:?}");
    assert_eq!(nodes.scripts_run().await, ran);
    assert_eq!(nodes.stats("wait", "calls").await, vec![0; 3]);
    assert_eq!(nodes.stats("wait", "rejected_calls").await, vec![0; 3]);
    let keys = common::keys_per_node(&container, &nodes.ports).await;
    assert_eq!(keys, vec![0; 3], "the refused write left nothing behind");
    handle.stop().await;
}

/// `RD-CACHE-018` — `ASK` during a migration spends the same budget, and the
/// client that received it keeps working.
#[tokio::test]
async fn rd_cache_018_the_client_survives_an_ask_redirect() {
    let (_container, handle, nodes, prefix) =
        plugin_on_cluster(json!({ "wait_replicas": 0 })).await;
    let cache = handle.cache();
    let key = "migrating";
    let (slot, from) = nodes.owner(&entry_key(&prefix, key)).await;
    let to = (from + 1) % nodes.clients.len();
    nodes.begin_move(slot, from, to).await;

    let (value, ttl) = (VALUE, Ttl::Indefinite);
    let req = PutRequest { key, value, ttl };
    let refused = cache.put_if_absent(req).await;
    assert!(
        matches!(
            &refused,
            Err(ClusterError::Provider {
                kind: ProviderErrorKind::ResourceExhausted,
                message,
            }) if message.contains("never executed")
        ),
        "{refused:?}"
    );
    assert_eq!(
        nodes.stats("evalsha", "rejected_calls").await,
        only_on(&nodes, from, 5)
    );

    // The write pool has one client. Had `ASK` ended its router, this would fail.
    nodes.finish_move(slot, from, to).await;
    let created = cache.put_if_absent(req).await.unwrap();
    assert_eq!(created.map(|entry| entry.version), Some(1));
    assert_eq!(nodes.stats("wait", "calls").await, only_on(&nodes, to, 1));
    handle.stop().await;
}

/// `RD-CACHE-019` — the write pool is closed by `stop()` and by a startup that
/// fails after it connected.
#[tokio::test]
async fn rd_cache_019_the_write_pool_does_not_outlive_the_plugin() {
    async fn connections(nodes: &common::ClusterNodes) -> Vec<u64> {
        let mut counts = Vec::new();
        for client in &nodes.clients {
            let info: String = client
                .info(Some(fred::types::InfoKind::Clients))
                .await
                .unwrap();
            let count = info
                .lines()
                .find_map(|line| line.trim().strip_prefix("connected_clients:"))
                .expect("INFO clients reports the count");
            counts.push(count.parse().unwrap());
        }
        counts
    }

    let (_container, config, ports) = common::start_redis_cluster().await;
    let nodes = common::ClusterNodes::connect(ports).await;
    // The `redis-cli` that created the cluster can still be connected at first,
    // so the baseline is the test's own client on each node, not a reading.
    let baseline = vec![1; nodes.clients.len()];
    let back_to_baseline = async || {
        common::wait_until(
            Duration::from_secs(5),
            Duration::from_millis(50),
            async || connections(&nodes).await == baseline,
        )
        .await
    };
    let start = |options| {
        let config = common::cluster_config_json(&config.url, options);
        RedisClusterPlugin::builder(config).build_and_start()
    };

    assert!(back_to_baseline().await, "{:?}", connections(&nodes).await);

    // Two clients in each of the two pools, whether or not `WAIT` is on.
    let open = |counts: &[u64]| counts.iter().all(|count| *count >= 1 + 2 + 2);
    for wait_replicas in [json!(null), json!(0)] {
        let handle = start(json!({ "pool_size": 2, "wait_replicas": wait_replicas }))
            .await
            .unwrap();
        let counts = connections(&nodes).await;
        assert!(open(&counts), "{counts:?}");
        handle.stop().await;
        assert!(back_to_baseline().await, "{:?}", connections(&nodes).await);
    }

    // The standalone lock plugin opens the same two pools of its own.
    let lock_config = common::lock_config_json(&config.url, json!({ "pool_size": 2 }));
    let handle = redis_cluster_plugin::RedisLockPlugin::builder(lock_config)
        .build_and_start()
        .await
        .unwrap();
    let counts = connections(&nodes).await;
    assert!(open(&counts), "{counts:?}");
    handle.stop().await;
    assert!(back_to_baseline().await, "{:?}", connections(&nodes).await);

    // Both fail after both pools connected: value watches are refused on a
    // cluster, and the server runs without AOF, so the durability hint fails the
    // preflight.
    for (options, field) in [
        (
            json!({ "value_watch_notifications": true }),
            "value_watch_notifications",
        ),
        (json!({ "durability": "fsync_always" }), "durability"),
    ] {
        let refused = start(options).await.err();
        assert!(
            matches!(&refused, Some(ClusterError::InvalidConfig { reason }) if reason.contains(field)),
            "{refused:?}"
        );
        assert!(
            back_to_baseline().await,
            "{field}: {:?}",
            connections(&nodes).await
        );
    }
}

/// `RD-CACHE-020` — a conditional write whose reply was lost after it ran is
/// reported as unknown, not sent again and answered from its own result.
#[tokio::test]
async fn rd_cache_020_a_write_with_a_lost_reply_is_not_sent_again() {
    let (_container, config) = common::start_redis().await;
    let proxy = common::ReplyDroppingProxy::start(&config.url).await;

    for waits in [false, true] {
        let options = json!({
            "pool_size": 1,
            "wait_replicas": wait_option(waits),
            "key_prefix": format!("lost-{waits}"),
        });
        let handle =
            RedisClusterPlugin::builder(common::cluster_config_json(&proxy.url(), options))
                .build_and_start()
                .await
                .expect("the plugin starts through the proxy");
        let cache = handle.cache();
        for write in ConditionalWrite::ALL {
            let key = format!("{write:?}");
            let before = (write != ConditionalWrite::PutIfAbsent).then_some(1);
            if before.is_some() {
                let (key, value, ttl) = (key.as_str(), VALUE, Ttl::Indefinite);
                cache.put(PutRequest { key, value, ttl }).await.unwrap();
            }

            proxy.drop_next_reply("EVALSHA");
            let lost = write.run(cache.as_ref(), &key, true).await;
            assert!(
                matches!(
                    &lost,
                    Err(ClusterError::Provider {
                        kind: ProviderErrorKind::ConnectionLost,
                        message,
                    }) if message.contains("outcome of the write is unknown")
                ),
                "{write:?}: {lost:?}"
            );
            // Answered only once the client has reconnected, and by then
            // anything it had queued for a resend has gone out.
            let version = cache.get(&key).await.unwrap().map(|entry| entry.version);
            let after = match write {
                ConditionalWrite::CompareAndDelete => None,
                ConditionalWrite::PutIfAbsent => Some(1),
                _ => Some(2),
            };
            assert_eq!(version, after, "{write:?} ran, which is the point");
            assert_eq!(proxy.times_sent("EVALSHA"), 1, "{write:?}");
            assert_eq!(proxy.times_sent("EVAL"), 0, "{write:?}");
        }
        handle.stop().await;
    }
}

async fn redis_time_ms(raw: &fred::clients::Client) -> u64 {
    let (seconds, micros): (u64, u64) = raw
        .custom(
            CustomCommand::new_static("TIME", ClusterHash::Random, false),
            Vec::<Value>::new(),
        )
        .await
        .unwrap();
    seconds * 1_000 + micros.div_euclid(1_000)
}

async fn wait_for_paused_writes(raw: &fred::clients::Client, count: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let clients: String = raw
                .custom(
                    CustomCommand::new_static("CLIENT LIST", ClusterHash::Random, false),
                    Vec::<Value>::new(),
                )
                .await
                .unwrap();
            let blocked = clients
                .lines()
                .filter(|line| {
                    line.split_whitespace().any(|field| {
                        field
                            .strip_prefix("flags=")
                            .is_some_and(|flags| flags.contains('b'))
                    })
                })
                .count();
            if blocked >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Redis queued the writes during CLIENT PAUSE");
}

#[tokio::test]
async fn deadline_guarded_cas_rejects_a_queued_script_after_cutoff() {
    let (_container, handle, cache, raw, _) = fixture(json!({
        "value_watch_notifications": true,
    }))
    .await;
    let key = "lease/queued";
    let ttl = Ttl::Of(Duration::from_secs(60));
    cache
        .put(PutRequest {
            key,
            value: VALUE,
            ttl,
        })
        .await
        .unwrap();
    let mut watch = cache
        .watch_prefix_with_values("lease/", "lease/")
        .await
        .unwrap();

    // Redis queues write scripts during CLIENT PAUSE. The key stays live after
    // the logical cutoff, so only TIME inside the eventual script can reject.
    let cutoff = redis_time_ms(&raw).await + 500;
    let _: () = raw
        .custom(
            CustomCommand::new_static("CLIENT PAUSE", ClusterHash::Random, false),
            vec![Value::from(1_500), Value::from("WRITE")],
        )
        .await
        .unwrap();
    assert!(redis_time_ms(&raw).await < cutoff);
    let expired = cache
        .compare_and_swap_value_before(key, VALUE, b"too late", ttl, cutoff)
        .await
        .unwrap_err();
    assert!(redis_time_ms(&raw).await >= cutoff);
    assert!(
        matches!(expired, ClusterError::CasConflict { current: Some(entry), .. }
        if entry.value == VALUE && entry.version == 1)
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), watch.recv())
            .await
            .is_err()
    );

    let published = cache
        .compare_and_swap_value_before(
            key,
            VALUE,
            b"renewed",
            ttl,
            redis_time_ms(&raw).await + 10_000,
        )
        .await
        .unwrap();
    assert_eq!(published.version, 2);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), watch.recv()).await.unwrap(),
        Some(cluster_sdk::CacheWatchEvent::ChangedWithValue { key: changed, entry })
            if changed == key && entry == published
    ));
    assert!(matches!(
        cache.compare_and_swap_value_before(key, VALUE, b"stale", ttl, redis_time_ms(&raw).await + 10_000).await,
        Err(ClusterError::CasConflict { current: Some(entry), .. }) if entry == published
    ));
    handle.stop().await;
}

#[tokio::test]
async fn queued_deadline_cas_cannot_overwrite_a_replacement() {
    let (_container, handle, cache, raw, prefix) =
        fixture(json!({ "pool_size": 4, "value_watch_notifications": true })).await;
    let key = "lease/replaced";
    cache
        .put(PutRequest {
            key,
            value: VALUE,
            ttl: Ttl::Indefinite,
        })
        .await
        .unwrap();
    let mut watch = cache
        .watch_prefix_with_values("lease/", "lease/")
        .await
        .unwrap();
    let cutoff = redis_time_ms(&raw).await + 20_000;
    let _: () = raw
        .custom(
            CustomCommand::new_static("CLIENT PAUSE", ClusterHash::Random, false),
            vec![Value::from(5_000), Value::from("WRITE")],
        )
        .await
        .unwrap();
    let replacement = tokio::spawn({
        let cache = cache.clone();
        async move {
            cache
                .compare_and_swap_value_with_notification(
                    key,
                    VALUE,
                    b"successor",
                    Ttl::Of(Duration::from_secs(60)),
                )
                .await
        }
    });
    wait_for_paused_writes(&raw, 1).await;
    let renewal = tokio::spawn({
        let cache = cache.clone();
        async move {
            cache
                .compare_and_swap_value_before(key, VALUE, b"stale", Ttl::Indefinite, cutoff)
                .await
        }
    });
    wait_for_paused_writes(&raw, 2).await;
    let _: () = raw
        .custom(
            CustomCommand::new_static("CLIENT UNPAUSE", ClusterHash::Random, false),
            Vec::<Value>::new(),
        )
        .await
        .unwrap();

    let successor = replacement.await.unwrap().unwrap();
    assert_eq!(successor.version, 2);
    assert!(matches!(
        renewal.await.unwrap(),
        Err(ClusterError::CasConflict { current: Some(entry), .. }) if entry == successor
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), watch.recv()).await.unwrap(),
        Some(cluster_sdk::CacheWatchEvent::ChangedWithValue { key: changed, entry })
            if changed == key && entry == successor
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), watch.recv())
            .await
            .is_err()
    );
    let remaining_ms: i64 = raw.pttl(entry_key(&prefix, key)).await.unwrap();
    assert!((50_000..=60_000).contains(&remaining_ms));
    handle.stop().await;
}
