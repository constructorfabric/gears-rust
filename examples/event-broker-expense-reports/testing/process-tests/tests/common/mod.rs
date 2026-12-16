//! Runs the example's processes together on loopback, from prebuilt binaries.
//!
//! Every test that starts a process first finds the binaries in the directory
//! `EBXR_BIN_DIR` names ([`Binaries`]); a missing variable or binary fails
//! that test. A test then starts those of these it needs, in this order:
//!
//! 1. a `TestIdp`, the HTTPS issuer of the users' tokens;
//! 2. the stock `flight-control` ([`FlightControl`]): the Directory, the
//!    platform registry and the edge, with a whole configuration the harness
//!    writes into its home directory, on SQLite;
//! 3. the stock broker's one-shot `publish-gts` job ([`EventBases`]), from a
//!    copy of the committed `event-broker.yaml` in its home directory, which
//!    publishes the event base types to flight-control's registry and exits;
//! 4. the reports service's one-shot `publish-gts` job ([`Contract`]), from a
//!    copy of the committed `service.yaml`, which publishes the example's
//!    contract to flight-control's registry and exits; it takes the proof of
//!    step 3, so it never runs before the broker's job;
//! 5. the policy process ([`Policy`]), from a copy of the committed
//!    `policy.yaml` in its home directory, pointed at flight-control;
//! 6. the stock broker's `run` ([`RunningBroker`]), from a copy of the
//!    committed `event-broker.yaml` in its home directory, pointed at
//!    flight-control, the policy and the `TestIdp`, with the cluster in
//!    memory; it takes the proof of step 4 and the running policy of step 5,
//!    so it never starts before either;
//! 7. the reports service ([`Service`]) in the api role, from a copy of the
//!    committed `service.yaml`, or in the worker role, from a copy of
//!    `service-worker.yaml`, pointed at flight-control, the policy and the
//!    `TestIdp`.
//!
//! The platform secret reaches each process only through the `APP__`
//! variables the committed configuration files' headers name, and the worker
//! client secrets only a worker process, as `WORKER_A_CLIENT_SECRET` and
//! `WORKER_B_CLIENT_SECRET`; never through a file the harness writes. Every
//! printed copy of a process's whole output, and every response body and
//! registry entity a test reads, has each planted secret redacted.
//! Every process starts from an empty environment but for `PATH`,
//! `SystemRoot`, `TMPDIR`, `TEMP` and `TMP`, so the test's own variables
//! (proxies, worker secrets) stay out. Each process but the service's job
//! logs JSON on its console; the harness reads `fields.message` and the named
//! fields of each line. The service's job logs as its file configures, and its
//! lines are read only as text.
//! Each listener gets a free loopback port.
//! A test publishes and reads as a user at the running broker
//! ([`BrokerCalls`]), and reads the broker's event stream frame by frame
//! ([`SseFrames`]), each frame bounded and redacted as a response body is.
//!
//! Each service process that runs a gear (`run`, `migrate`) gets
//! `REPORTS_DATABASE_URL`, the reports database's DSN, naming the SQLite
//! file `reports.db` in its own home directory; `check` and `publish-gts`
//! connect to no database and get none. A test shares one file between
//! processes only through a [`ReportsDatabase`], whose DSN it passes to each
//! of them, and reads or writes that file itself while none of them runs, or
//! through the two methods of [`ReportsDatabase`] that wait for the lock a
//! running worker may hold.
//!
//! Every file a process writes is under its home directory, a `TempDir`
//! removed after the process is killed, when the value that owns both is
//! dropped. Flight-control can be stopped and restarted in place, with the
//! same configuration, home directory, ports and secret, so its registry
//! keeps every document published before the stop.

mod binaries;
mod broker;
mod calls;
mod expected;
mod flight_control;
mod policy;
mod process;
mod secrets;
mod service;
mod sse;

pub use binaries::Binaries;
pub use broker::{Broker, BrokerTopology, EventBases, RunningBroker};
pub use calls::BrokerCalls;
pub use expected::expected_document;
pub use flight_control::FlightControl;
pub use policy::Policy;
pub use process::{
    Output, POLL_INTERVAL, START_BOUND, error_block, events, position, publications_finished,
    static_overrides,
};
pub use secrets::{
    PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET, WRONG_SECRET, assert_never_logged,
    json_body, redact,
};
pub use service::{Changes, Contract, LineEdit, ReportsDatabase, Role, Service, Topology};
pub use sse::SseFrames;
