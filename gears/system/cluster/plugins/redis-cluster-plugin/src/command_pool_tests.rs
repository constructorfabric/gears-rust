//! Tests for [`crate::command_pool`] — TESTING.md §2 and §4.5.

use cluster_sdk::ClusterError;
use fred::error::{Error, ErrorKind};
use fred::types::{Builder, ConnectHandle};

use super::CommandPool;

fn pool_over(connections: &[ConnectHandle]) -> CommandPool {
    let pool = Builder::default_centralized()
        .build_pool(connections.len().max(1))
        .expect("a pool builds without connecting");
    CommandPool::new(pool, connections)
}

/// Every shape a lost connection takes, conditional write or not.
fn lost_connections() -> Vec<Error> {
    [
        (ErrorKind::IO, "Connection closed."),
        (ErrorKind::Timeout, "Request timed out."),
        (ErrorKind::Canceled, "Canceled."),
        (ErrorKind::Canceled, "Connection closed unexpectedly."),
        (ErrorKind::Unknown, "Too many failed write attempts."),
        (ErrorKind::Unknown, "Failed to route command."),
    ]
    .map(|(kind, details)| Error::new(kind, details))
    .into()
}

fn all_retryable(pool: &CommandPool) -> Vec<bool> {
    lost_connections()
        .into_iter()
        .flat_map(|err| {
            [
                pool.map_error(err.clone()).is_retryable(),
                ClusterError::from(pool.map_write_error(err)).is_retryable(),
            ]
        })
        .collect()
}

#[tokio::test]
async fn a_lost_connection_is_retryable_until_the_last_client_gives_up() {
    let gave_up: ConnectHandle = tokio::spawn(async { Ok(()) });
    let retrying: ConnectHandle = tokio::spawn(std::future::pending());
    while !gave_up.is_finished() {
        tokio::task::yield_now().await;
    }

    let pool = pool_over(&[gave_up, retrying]);
    assert!(all_retryable(&pool).iter().all(|retryable| *retryable));

    let gave_up: ConnectHandle = tokio::spawn(async { Ok(()) });
    while !gave_up.is_finished() {
        tokio::task::yield_now().await;
    }
    let pool = pool_over(&[gave_up]);
    assert!(all_retryable(&pool).iter().all(|retryable| !*retryable));
}

#[tokio::test]
async fn a_closed_pool_answers_with_final_errors_for_every_clone() {
    let pool = pool_over(&[]);
    let clone = pool.clone();
    assert!(all_retryable(&clone).iter().all(|retryable| *retryable));
    pool.mark_closed();
    assert!(all_retryable(&clone).iter().all(|retryable| !*retryable));
}

/// A command without a timeout must not wait on a client that gave up while
/// another client of the pool keeps the pool alive.
#[tokio::test]
async fn a_client_that_gave_up_is_noticed_in_a_pool_that_did_not() {
    let gave_up: ConnectHandle = tokio::spawn(async { Ok(()) });
    let retrying: ConnectHandle = tokio::spawn(std::future::pending());
    let pool = pool_over(&[gave_up, retrying]);
    let clients = pool.clients();
    let bound = std::time::Duration::from_secs(5);

    let gone = tokio::time::timeout(bound, pool.client_gone(&clients[0]))
        .await
        .expect("the client that gave up is noticed");
    assert!(gone.is_retryable(), "the other client can still answer");
    tokio::time::timeout(bound / 5, pool.client_gone(&clients[1]))
        .await
        .expect_err("the client that is retrying is waited for");

    pool.abort_connections();
    let gone = tokio::time::timeout(bound, pool.client_gone(&clients[1]))
        .await
        .expect("aborting ends every connection");
    assert!(!gone.is_retryable(), "no client is left");
}

#[test]
fn a_reply_the_plugin_cannot_read_is_not_a_lost_connection() {
    let pool = pool_over(&[]);
    for kind in [ErrorKind::Parse, ErrorKind::Protocol] {
        let failed = pool.map_write_error(Error::new(kind, "unexpected reply"));
        assert!(failed.may_have_run, "the write was sent");
        assert!(!failed.error.is_retryable(), "asking again reads the same");
    }
}

/// `RD-LIFE-013` — once the reconnect policy is exhausted, every operation
/// answers with a final error.
///
/// In the crate because the shipped policy takes about six minutes to run out
/// and only the connect step can be given another one.
#[cfg(feature = "integration")]
#[tokio::test]
async fn rd_life_013_errors_are_final_once_the_reconnect_policy_is_exhausted() {
    use std::time::Duration;

    use cluster_sdk::ClusterCacheBackend;
    use cluster_sdk::cache::{PutRequest, Ttl};
    use fred::types::config::{Config, ReconnectPolicy};

    use crate::test_support::common;

    let (_container, config) = common::start_redis().await;
    let proxy = common::ReplyDroppingProxy::start(&config.url).await;
    let mut builder = Builder::from_config(Config::from_url(&proxy.url()).expect("valid URL"));
    builder
        .set_policy(ReconnectPolicy::new_constant(3, 100))
        .with_performance_config(|perf| {
            perf.default_command_timeout = Duration::from_millis(500);
        });
    let pool = crate::connect::open_pool(&builder, 2)
        .await
        .expect("the pool connects through the proxy");
    let scripts = crate::scripts::load_catalog(
        &crate::scripts::PoolScriptExecutor::new(pool.clone()),
        crate::scripts::CACHE_SCRIPTS,
    )
    .await
    .expect("the scripts load");
    let cache = crate::cache::tests::cache_over(
        pool.clone(),
        scripts,
        "exhausted",
        crate::config::WatchMode::Disabled,
    );

    proxy.cut();
    let while_retrying = cache.compare_and_delete("k", b"v").await;
    assert!(
        while_retrying
            .as_ref()
            .is_err_and(ClusterError::is_retryable),
        "{while_retrying:?}"
    );

    let gone = common::wait_until(
        Duration::from_secs(20),
        Duration::from_millis(20),
        async || pool.is_gone(),
    )
    .await;
    assert!(gone, "three attempts run out quickly");

    let (key, value, ttl) = ("k", b"v".as_slice(), Ttl::Indefinite);
    let read = cache.get(key).await.map(|_| ());
    let write = cache.put(PutRequest { key, value, ttl }).await;
    let conditional = cache.compare_and_delete(key, value).await.map(|_| ());
    let scan = cache.scan_prefix("").await.map(|_| ());
    for answer in [read, write, conditional, scan] {
        assert!(
            matches!(
                &answer,
                Err(err @ ClusterError::Provider { message, .. })
                    if !err.is_retryable() && message.contains("will not reconnect")
            ),
            "{answer:?}"
        );
    }
    crate::shutdown::close_pool(&pool).await;
}
