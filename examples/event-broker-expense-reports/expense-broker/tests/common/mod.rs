//! Runs the compiled `expense-broker` against the committed
//! `examples/event-broker-expense-reports/config/broker.yaml` and a `TestIdp`.
//!
//! The broker reads the committed file. A test changes only what a local run
//! must change, and each key takes one of two routes:
//!
//! - through the `APP__` environment layer: `server.home_dir` (also expanded by
//!   the event log's `path`), `api-gateway.config.bind_addr` and
//!   `oidc-authn-plugin.config.s2s_oauth.discovery_url`;
//! - through a copy of the committed file in the broker's home directory, for
//!   values the environment layer cannot reach inside a list: the trusted
//!   issuer's `issuer` and `discovery_url`, and
//!   `http_client.custom_ca_certificate_paths`. Writing the copy asserts that it
//!   differs from the committed file in exactly those three lines.
//!
//! Every file the broker writes, the copy and the `IdP`'s CA bundle included,
//! is under the broker's home directory, a `TempDir` removed when the
//! [`Broker`] is dropped.

mod broker_process;

pub use broker_process::{Broker, Finished, Reply, SseFrames};
