//! The stock `flight-control` with the committed `flight-control.yaml`: the
//! file loads.
//!
//! A test goes to the target of the process it asserts; past about 25 tests, split by subject.

#[expect(
    dead_code,
    reason = "the harness serves every process-tests target; this target starts only \
              flight-control, so the items for the others are unused here"
)]
#[expect(
    unused_imports,
    reason = "the harness serves every process-tests target; this target starts only \
              flight-control, so the items for the others are unused here"
)]
mod common;

use common::{Binaries, FlightControl};

#[tokio::test(flavor = "multi_thread")]
async fn the_committed_flight_control_configuration_loads() {
    let binaries = Binaries::from_env();

    let finished = FlightControl::print_committed_config(&binaries).await;

    assert!(finished.status.success(), "{}", finished.output.text());
    assert_eq!(
        finished.output.redacted_lines().first().map(String::as_str),
        Some("Effective configuration:"),
        "{}",
        finished.output.text()
    );
}
