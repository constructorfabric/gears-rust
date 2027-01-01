//! Pinned workspace PostgreSQL, shared while fixtures live; isolated schemas per test.
use std::{
    ops::Deref,
    sync::{Arc, Weak},
    time::Duration,
};
use testcontainers::{ContainerAsync, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;

struct Server {
    url: String,
    _container: ContainerAsync<Postgres>,
}
static SERVER: tokio::sync::Mutex<Weak<Server>> = tokio::sync::Mutex::const_new(Weak::new());

pub struct Database {
    pub url: String,
    _server: Option<Arc<Server>>,
}
impl Deref for Database {
    type Target = str;
    fn deref(&self) -> &str {
        &self.url
    }
}
#[expect(
    clippy::expect_used,
    reason = "Fixture setup must fail the test immediately if an invariant or dependency is unavailable."
)]
pub async fn database() -> Database {
    report_panics_immediately();
    // Child processes inherit the parent's owned fixture, never start another server.
    if let Ok(url) = std::env::var("DURABLE_TEST_PG_URL") {
        assert!(
            url.starts_with("postgres:") || url.starts_with("postgresql:"),
            "DURABLE_TEST_PG_URL must be a PostgreSQL URL"
        );
        return Database { url, _server: None };
    }
    let mut cached = SERVER.lock().await;
    let server = if let Some(server) = cached.upgrade() {
        server
    } else {
        let container = within(
            CONTAINER_START_TIMEOUT,
            "starting the PostgreSQL container",
            test_containers::postgres().start(),
        )
        .await
        .expect("integration tests require Docker and pinned PostgreSQL");
        let host = within(
            FIXTURE_STEP_TIMEOUT,
            "the PostgreSQL container host",
            container.get_host(),
        )
        .await
        .expect("PostgreSQL host");
        let port = within(
            FIXTURE_STEP_TIMEOUT,
            "the PostgreSQL container port",
            container.get_host_port_ipv4(5432),
        )
        .await
        .expect("PostgreSQL port");
        let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
        install_shared_extensions(&url).await;
        let server = Arc::new(Server {
            url,
            _container: container,
        });
        *cached = Arc::downgrade(&server);
        server
    };
    Database {
        url: server.url.clone(),
        _server: Some(server),
    }
}

/// Installs the extensions of the shared Apalis schema into `public` before any test
/// connects.
///
/// The Apalis migrations run `CREATE EXTENSION IF NOT EXISTS hstore` without a schema,
/// so the extension lands in the first schema of the migrating session's
/// `search_path`. Tests use one schema each (`options=-csearch_path=<schema>,public`)
/// and every container restart runs the migrations again. Whichever test migrated
/// first would own the `hstore` type, and every other schema would fail each enqueue
/// with "type named hstore[] not found", so its runs would never start.
#[expect(
    clippy::expect_used,
    reason = "Fixture setup must fail the test immediately if an invariant or dependency is unavailable."
)]
async fn install_shared_extensions(url: &str) {
    use sea_orm::ConnectionTrait;
    let admin = within(
        FIXTURE_STEP_TIMEOUT,
        "connecting to the fixture PostgreSQL",
        sea_orm::Database::connect(url),
    )
    .await
    .expect("connect to the fixture PostgreSQL");
    within(
        FIXTURE_STEP_TIMEOUT,
        "installing hstore into public",
        admin.execute_unprepared("CREATE EXTENSION IF NOT EXISTS hstore SCHEMA public"),
    )
    .await
    .expect("install hstore into public");
    within(
        FIXTURE_STEP_TIMEOUT,
        "closing the fixture connection",
        admin.close(),
    )
    .await
    .expect("close the fixture connection");
}

/// Longest wait for the container to start; covers an image pull on a cold host.
const CONTAINER_START_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest wait for any other fixture step. Each takes well under a second.
const FIXTURE_STEP_TIMEOUT: Duration = Duration::from_secs(60);

/// Awaits `future`, panicking with `what` if it takes longer than `limit`.
///
/// The fixture runs while it holds `SERVER`, so an unbounded step would block every
/// test waiting for the fixture, with no message.
///
/// The step is boxed before the returned future exists. An `async fn` would hold it
/// inline, and `database()` is awaited by most tests of the crate, so every one of
/// them would carry the largest step (the container start) in its own future.
fn within<F: std::future::Future>(
    limit: Duration,
    what: &str,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    let step = tokio::time::timeout(limit, Box::pin(future));
    async move {
        step.await
            .unwrap_or_else(|_| panic!("test fixture: {what} did not finish within {limit:?}"))
    }
}

/// Writes every panic to stderr as it happens, then runs the previous hook.
///
/// `cargo test` captures test output and prints failures only after the last test
/// ends, so a test that fails while another one hangs left no message in the CI log.
/// The capture covers the `print!` family and the default hook's output, not direct
/// writes to the stderr handle. Panics that a test expects are reported as well.
fn report_panics_immediately() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            use std::io::Write as _;
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("<unnamed>");
            drop(writeln!(
                std::io::stderr().lock(),
                "[durable-test] panic in '{name}' (the test may expect it; its result follows): {info}"
            ));
            previous(info);
        }));
    });
}
