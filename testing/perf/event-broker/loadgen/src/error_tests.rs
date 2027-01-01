use event_broker_sdk::EventBrokerError;

use super::{LoadgenError, RunEnd};

#[test]
fn refused_input_exits_with_code_two_and_later_failures_with_one() {
    let codes: Vec<u8> = [
        LoadgenError::Unsupported {
            field: "encoding".to_owned(),
            value: "binary".to_owned(),
        },
        LoadgenError::Invalid("tenants is empty".to_owned()),
        LoadgenError::from(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
        LoadgenError::ReadPhase {
            path: "/missing.json".to_owned(),
            source: std::io::Error::from(std::io::ErrorKind::NotFound),
        },
        LoadgenError::InvalidReplica {
            replica: 3,
            replicas: 3,
        },
        LoadgenError::InvalidLabel("ph0_p1".to_owned()),
        LoadgenError::WriteReport {
            path: "/report.json".to_owned(),
            detail: "read-only file system".to_owned(),
        },
        LoadgenError::Client(EventBrokerError::Transport("no route".to_owned())),
    ]
    .iter()
    .map(LoadgenError::exit_code)
    .collect();

    assert_eq!(codes, vec![2, 2, 2, 2, 2, 1, 1, 1]);
}

#[test]
fn a_panicked_task_exits_one_even_in_an_interrupted_run() {
    let codes = [
        RunEnd {
            task_failed: false,
            interrupted: false,
        },
        RunEnd {
            task_failed: false,
            interrupted: true,
        },
        RunEnd {
            task_failed: true,
            interrupted: false,
        },
        RunEnd {
            task_failed: true,
            interrupted: true,
        },
    ]
    .map(RunEnd::exit_code);

    assert_eq!(codes, [0, 130, 1, 1]);
}
