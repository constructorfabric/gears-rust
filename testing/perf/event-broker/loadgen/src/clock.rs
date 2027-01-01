//! Wall-clock time in Unix nanoseconds, the unit of every phase-file time.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

/// Now, in nanoseconds since the Unix epoch; 0 for a clock set before 1970.
#[must_use]
pub fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

/// Sleeps until `target_unix_ns`, or until `shutdown` turns true. Returns
/// `false` when shutdown cut the sleep short.
pub async fn sleep_until_unix_ns(
    target_unix_ns: u64,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    let sleep = tokio::time::sleep(Duration::from_nanos(
        target_unix_ns.saturating_sub(now_unix_ns()),
    ));
    tokio::pin!(sleep);
    loop {
        if *shutdown.borrow_and_update() {
            return false;
        }
        tokio::select! {
            () = &mut sleep => return !*shutdown.borrow(),
            changed = shutdown.changed() => {
                if changed.is_err() {
                    // No sender is left, so shutdown can no longer come.
                    sleep.await;
                    return true;
                }
            }
        }
    }
}
