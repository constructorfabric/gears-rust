use std::collections::HashSet;

use crate::enums::{
    BackoffKind, CancelMode, DependencyMode, DetailLevel, Fault, PredecessorFailureAction,
    QueueKind, QueueOrder, SearchOrder, TaskEventType, TaskResultCode, TaskState, TimerType,
    Urgency, WaitConditionState, WaitKind, WaitMode, WaitTimeoutAction,
};

/// Generates one test per enum: codes and names are unique, decode back to
/// the same variant, and an unknown value gives `Unknown`.
macro_rules! round_trip_tests {
    ($($test:ident: $ty:ident),+ $(,)?) => {$(
        #[test]
        fn $test() {
            let mut codes = HashSet::new();
            let mut names = HashSet::new();
            for v in $ty::ALL {
                let code = v.code().unwrap_or(u8::MAX);
                assert!(codes.insert(code), "code {code} is repeated");
                assert_eq!($ty::from_code(code), *v);
                assert!(names.insert(v.as_str()), "name {v} is repeated");
                assert_eq!($ty::parse(v.as_str()), *v);
                assert!(v.is_known());
            }
            assert!(!codes.contains(&u8::MAX));
            assert_eq!($ty::from_code(250), $ty::Unknown);
            assert_eq!($ty::parse("a_value_from_the_future"), $ty::Unknown);
            assert_eq!($ty::Unknown.code(), None);
            assert_eq!($ty::Unknown.as_str(), "unknown");
            assert!(!$ty::Unknown.is_known());
        }
    )+};
}

round_trip_tests! {
    task_state_round_trips: TaskState,
    task_result_code_round_trips: TaskResultCode,
    urgency_round_trips: Urgency,
    wait_kind_round_trips: WaitKind,
    wait_condition_state_round_trips: WaitConditionState,
    wait_mode_round_trips: WaitMode,
    wait_timeout_action_round_trips: WaitTimeoutAction,
    timer_type_round_trips: TimerType,
    cancel_mode_round_trips: CancelMode,
    dependency_mode_round_trips: DependencyMode,
    predecessor_failure_action_round_trips: PredecessorFailureAction,
    backoff_kind_round_trips: BackoffKind,
    fault_round_trips: Fault,
    queue_kind_round_trips: QueueKind,
    queue_order_round_trips: QueueOrder,
    search_order_round_trips: SearchOrder,
    detail_level_round_trips: DetailLevel,
    task_event_type_round_trips: TaskEventType,
}

/// The stored codes are a contract with the database: they must never change.
#[test]
fn stored_codes_are_pinned() {
    let states: Vec<(Option<u8>, &str)> = TaskState::ALL
        .iter()
        .map(|s| (s.code(), s.as_str()))
        .collect();
    assert_eq!(
        states,
        vec![
            (Some(1), "scheduled"),
            (Some(2), "queued"),
            (Some(3), "blocked"),
            (Some(4), "paused"),
            (Some(5), "claimed"),
            (Some(6), "running"),
            (Some(7), "waiting"),
            (Some(10), "completed"),
            (Some(11), "failed"),
            (Some(12), "cancelled"),
            (Some(13), "dead_lettered"),
        ]
    );
    let results: Vec<(Option<u8>, &str)> = TaskResultCode::ALL
        .iter()
        .map(|s| (s.code(), s.as_str()))
        .collect();
    assert_eq!(
        results,
        vec![
            (Some(1), "success"),
            (Some(2), "warning"),
            (Some(3), "error"),
            (Some(4), "cancelled"),
            (Some(5), "timed_out"),
            (Some(6), "forcibly_cancelled"),
            (Some(7), "superseded"),
            (Some(8), "dependency_failed"),
        ]
    );
    // `critical` sorts before `normal`, so an ascending index serves it first.
    assert_eq!(Urgency::Critical.code(), Some(0));
    assert_eq!(Urgency::Normal.code(), Some(1));
    assert_eq!(WaitKind::ALL.len(), 4);
    assert_eq!(TaskEventType::ALL.len(), 28);
    let history_only: Vec<_> = TaskEventType::ALL
        .iter()
        .filter(|event| !event.is_published())
        .collect();
    assert_eq!(
        history_only,
        vec![
            &TaskEventType::TaskRenamed,
            &TaskEventType::TaskNotesUpdated
        ]
    );
    assert_eq!(TaskEventType::TaskRenamed.gts_segment(), None);
}

#[test]
fn there_are_eleven_states_and_four_are_terminal() {
    assert_eq!(TaskState::ALL.len(), 11);
    let terminal: Vec<TaskState> = TaskState::ALL
        .iter()
        .copied()
        .filter(|s| s.is_terminal())
        .collect();
    assert_eq!(
        terminal,
        vec![
            TaskState::Completed,
            TaskState::Failed,
            TaskState::Cancelled,
            TaskState::DeadLettered
        ]
    );
    assert!(!TaskState::Unknown.is_terminal());
    assert!(TaskState::Claimed.is_leased() && TaskState::Running.is_leased());
    assert!(!TaskState::Queued.is_leased());
}

#[test]
fn each_result_code_belongs_to_the_states_the_prd_allows() {
    use TaskResultCode as R;
    use TaskState as S;
    let allowed = [
        (S::Completed, vec![R::Success, R::Warning]),
        (S::Failed, vec![R::Error, R::TimedOut]),
        (S::DeadLettered, vec![R::Error, R::TimedOut]),
        (
            S::Cancelled,
            vec![
                R::Cancelled,
                R::ForciblyCancelled,
                R::Superseded,
                R::DependencyFailed,
            ],
        ),
    ];
    for (state, codes) in &allowed {
        for code in R::ALL {
            assert_eq!(
                state.allows_result(*code),
                codes.contains(code),
                "{state} with {code}"
            );
        }
        assert!(!state.allows_result(R::Unknown));
    }
    for state in S::ALL.iter().filter(|s| !s.is_terminal()) {
        for code in R::ALL {
            assert!(!state.allows_result(*code), "{state} must have no result");
        }
    }
}

#[test]
fn a_worker_may_report_only_four_result_codes() {
    let by_worker: Vec<TaskResultCode> = TaskResultCode::ALL
        .iter()
        .copied()
        .filter(|c| c.worker_may_report())
        .collect();
    assert_eq!(
        by_worker,
        vec![
            TaskResultCode::Success,
            TaskResultCode::Warning,
            TaskResultCode::Error,
            TaskResultCode::Cancelled
        ]
    );
    assert!(TaskResultCode::Warning.is_success());
    assert!(!TaskResultCode::Error.is_success());
}

#[test]
fn event_types_have_camel_case_names_and_snake_case_gts_segments() {
    assert_eq!(TaskEventType::TaskCreated.as_str(), "taskCreated");
    assert_eq!(
        TaskEventType::TaskCreated.gts_segment().as_deref(),
        Some("task_created")
    );
    assert_eq!(
        TaskEventType::WaitConditionSatisfied
            .gts_segment()
            .as_deref(),
        Some("wait_condition_satisfied")
    );
    assert_eq!(
        TaskEventType::SlaBreached.gts_segment().as_deref(),
        Some("sla_breached")
    );
    assert_eq!(TaskEventType::Unknown.gts_segment(), None);
}
