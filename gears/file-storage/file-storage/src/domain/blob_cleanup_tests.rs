use super::*;

fn task(attempts: i32) -> BlobCleanupTask {
    BlobCleanupTask {
        task_id: Uuid::nil(),
        file_id: Uuid::nil(),
        version_id: Uuid::nil(),
        backend_id: "mem".to_owned(),
        backend_path: "/f/v".to_owned(),
        attempts,
    }
}

#[test]
fn retry_delay_doubles_and_is_capped() {
    let now = OffsetDateTime::UNIX_EPOCH;
    for (attempts, delay_secs) in [
        (0, 60),
        (1, 120),
        (5, 1920),
        (6, 3600),
        (60, 3600),
        (i32::MAX, 3600),
    ] {
        let (next_attempts, due) = task(attempts).after_failure(now);
        assert_eq!(next_attempts, attempts.saturating_add(1));
        assert_eq!(
            due - now,
            Duration::seconds(delay_secs),
            "attempts={attempts}"
        );
    }
}
