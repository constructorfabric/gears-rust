//! Tests for [`crate::wait`] — TESTING.md §2 and §4.2.

use cluster_sdk::{ClusterError, ProviderErrorKind};
use fred::clients::Pool;
use fred::types::config::Config;

use super::{WaitPolicy, WriteConnection};
use crate::command_pool::CommandPool;

#[test]
fn no_wait_replicas_is_no_policy_at_all() {
    // Whatever the timeout says: `wait_replicas` is the switch, and
    // `wait_timeout_ms` carries a default even when nothing reads it.
    assert_eq!(
        WaitPolicy::from_config(None, 1_000).expect("an absent policy cannot fail"),
        WaitPolicy::Disabled
    );
}

#[test]
fn a_configured_policy_carries_both_operator_values() {
    let policy = WaitPolicy::from_config(Some(2), 2_500).expect("2500 ms fits in an i64");
    let WaitPolicy::Enabled(target) = policy else {
        panic!("a configured `wait_replicas` must enable the policy, got {policy:?}");
    };
    // Rendered rather than destructured: the fields are private precisely so
    // nothing outside `wait.rs` reads them, and the `WAIT` line is what a short
    // count reports back to the operator.
    assert_eq!(
        format!("{target:?}"),
        "WaitTarget { replicas: 2, timeout_ms: 2500 }"
    );
}

#[test]
fn a_wait_timeout_too_large_for_wait_fails_startup_rather_than_clamping() {
    // The failure this type exists to make impossible: `WAIT`'s timeout argument
    // is signed, so a `u64` past `i64::MAX` has no honest rendering. Clamping it
    // would turn an unreadable config into `WAIT 1 9223372036854775807` — a
    // ~292-million-year deadline nobody asked for and no operator would see.
    let rejected = WaitPolicy::from_config(Some(1), u64::MAX);
    assert!(
        matches!(
            rejected,
            Err(ClusterError::InvalidConfig { ref reason })
                if reason.contains("wait_timeout_ms") && reason.contains("18446744073709551615")
        ),
        "an unrepresentable wait_timeout_ms must be rejected as config, got {rejected:?}"
    );
}

#[test]
fn the_largest_representable_timeout_is_still_accepted() {
    // The boundary is `i64::MAX`, not something short of it: rejecting a value
    // `WAIT` can express would be its own bug.
    let policy = WaitPolicy::from_config(Some(1), i64::MAX.unsigned_abs());
    assert!(
        matches!(policy, Ok(WaitPolicy::Enabled(_))),
        "i64::MAX ms is representable and must be accepted, got {policy:?}"
    );
}

#[test]
fn a_cluster_slot_without_a_known_primary_is_a_connection_error() {
    let config = Config::from_url("redis-cluster://127.0.0.1:6379").expect("valid cluster URL");
    // The client has no routing table until it connects and learns the slot map.
    let pool: CommandPool = Pool::new(config, None, None, None, 1)
        .expect("a single-client pool builds")
        .into();
    let key = "cluster:c:{directory}";
    let enabled = WaitPolicy::from_config(Some(1), 50).expect("valid WAIT policy");
    let slot = fred::util::redis_keyslot(key.as_bytes());
    for policy in [WaitPolicy::Disabled, enabled] {
        assert!(matches!(
            WriteConnection::new(&pool, pool.next_connected(), key, policy),
            Err(ClusterError::Provider {
                kind: ProviderErrorKind::ConnectionLost,
                message,
            }) if message == format!("no Redis primary is known for key slot {slot}")
        ));
    }
}

/// RD-CACHE-013: a reconnected client cannot confirm an earlier write.
#[cfg(feature = "integration")]
#[tokio::test]
async fn rd_cache_013_reconnect_invalidates_replication_confirmation() {
    use std::time::Duration;

    use fred::interfaces::{ClientLike, EventInterface};
    use fred::types::{Builder, ClusterHash, CustomCommand, Value};

    use crate::scripts::{CACHE_PUT_IF_ABSENT, ScriptExecutor};
    use crate::test_support::common;

    let (_container, config) = common::start_redis().await;
    let client = Builder::from_config(Config::from_url(&config.url).expect("valid fixture URL"))
        .with_performance_config(|perf| perf.default_command_timeout = Duration::from_secs(5))
        .set_policy(crate::connect::reconnect_policy())
        .build()
        .expect("client builds");
    let mut reconnects = client.reconnect_rx();
    client.init().await.expect("client connects");
    tokio::time::timeout(Duration::from_secs(5), reconnects.recv())
        .await
        .expect("initial connection notification arrives")
        .expect("connection notifications stay open");
    let raw = common::raw_client(&config.url).await;
    let id: i64 = client
        .custom(
            CustomCommand::new_static("CLIENT ID", ClusterHash::Random, false),
            Vec::<Value>::new(),
        )
        .await
        .expect("read the script client's socket ID");
    let pool: CommandPool = Pool::from_clients(vec![client])
        .expect("single-client pool builds")
        .into();
    let key = "cluster:c:reconnect";
    let policy = WaitPolicy::from_config(Some(0), 50).expect("valid WAIT policy");
    let write = WriteConnection::new(&pool, pool.next_connected(), key, policy)
        .expect("pin the connected client");
    let result = write
        .client
        .eval_source(
            CACHE_PUT_IF_ABSENT.source,
            key,
            &[Value::from("first"), Value::from("-1"), Value::from("")],
        )
        .await
        .expect("conditional write succeeds on the original connection");
    assert_eq!(result, Value::Integer(1));

    let killed: i64 = raw
        .custom(
            CustomCommand::new_static("CLIENT KILL", ClusterHash::Random, false),
            vec![Value::from("ID"), Value::Integer(id)],
        )
        .await
        .expect("disconnect the original socket");
    assert_eq!(killed, 1);
    tokio::time::timeout(Duration::from_secs(5), reconnects.recv())
        .await
        .expect("the client reconnects")
        .expect("connection notifications stay open");

    assert!(matches!(
        write.wait().await,
        Err(ClusterError::Provider {
            kind: ProviderErrorKind::ConnectionLost,
            message,
        }) if message.contains("replication is unconfirmed")
    ));
    assert_eq!(common::command_calls(&raw, "wait").await, 0);
    pool.quit().await.expect("close the reconnected pool");
}
