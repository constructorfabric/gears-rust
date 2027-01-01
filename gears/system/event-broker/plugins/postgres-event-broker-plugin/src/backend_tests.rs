use event_broker_sdk::backend::{Backend, Phase, Role};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::backend::PostgresBackend;
use crate::settings::PostgresSettings;
use crate::shared::Shared;

/// `start` returns with nothing connected, and a backend whose server does not
/// answer does not count as started, stopped or not. Nothing listens on port 1.
#[tokio::test(flavor = "multi_thread")]
async fn a_backend_whose_server_is_unreachable_is_not_started() {
    // `stop` waits out a connect attempt in progress, which the acquire
    // timeout bounds.
    let settings = serde_json::Map::from_iter([
        (
            "url".to_owned(),
            json!("postgres://postgres:postgres@127.0.0.1:1/postgres"),
        ),
        ("pool_acquire_timeout_ms".to_owned(), json!(100)),
    ]);
    let backend = PostgresBackend::new(Shared::new(
        PostgresSettings::parse(&settings).unwrap(),
        Role::Standalone,
    ));
    let after_build = *backend.phase().borrow();

    backend.start().await.unwrap();
    let after_start = *backend.phase().borrow();
    backend.stop(CancellationToken::new()).await;
    let after_stop = *backend.phase().borrow();

    assert_eq!(
        (after_build, after_start, after_stop),
        (Phase::Starting, Phase::Starting, Phase::Starting)
    );
}
