//! The performance suite's rendered broker config passes the binary's offline check.
#![cfg(feature = "oidc-authn")]

use std::process::{Command, Stdio};

/// The validation-profile broker document the suite renders (`tests/test_render.py`).
const GOLDEN: &str = "testing/perf/event-broker/tests/golden/validation/eb-standalone-1.yaml";

#[test]
fn the_rendered_validation_broker_config_passes_check() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    let config = repo_root.join(GOLDEN);
    assert!(config.is_file(), "{} is missing", config.display());
    let home = tempfile::tempdir().expect("temp home");

    let output = Command::new(env!("CARGO_BIN_EXE_cf-gears-event-broker-server"))
        .arg("--config")
        .arg(&config)
        .arg("check")
        .env_clear()
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("APP__SERVER__HOME_DIR", home.path())
        .env("APP__OOP_HTTP__INTERNAL_AUTH__SECRET", "perf-suite-check")
        .stdin(Stdio::null())
        .output()
        .expect("run the broker check");

    assert!(
        output.status.success(),
        "check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
