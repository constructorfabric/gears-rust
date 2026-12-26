//! The steps of a user deletion, in the order in which its fakes were called.
//! A test can let one of them fail, and can stop the work at one of them, as a
//! crash of the process would.

use std::sync::Mutex;

use tokio::sync::Notify;

/// Where [`Steps::stop_at`] stops the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moment {
    /// The step has no effect.
    Before,
    /// The step has its effect, and nobody gets the answer.
    After,
}

#[derive(Default)]
pub struct Steps {
    taken: Mutex<Vec<&'static str>>,
    broken: Mutex<Option<&'static str>>,
    stop: Mutex<Option<(&'static str, Moment)>>,
    stopped: Notify,
}

impl Steps {
    /// The steps that had an effect since the last call.
    pub fn take(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.taken.lock().expect("lock"))
    }

    /// Fail every call of this step from now on, or none.
    pub fn break_step(&self, step: Option<&'static str>) {
        *self.broken.lock().expect("lock") = step;
    }

    /// Never return from the next call of `step`.
    pub fn stop_at(&self, step: &'static str, moment: Moment) {
        *self.stop.lock().expect("lock") = Some((step, moment));
    }

    /// Wait until the work has stopped.
    pub async fn stopped(&self) {
        self.stopped.notified().await;
    }

    /// Run `effect`, the effect of `step`. `None` when the step is broken.
    pub async fn run<T>(&self, step: &'static str, effect: impl FnOnce() -> T) -> Option<T> {
        self.stop_here(step, Moment::Before).await;
        if *self.broken.lock().expect("lock") == Some(step) {
            return None;
        }
        let result = effect();
        self.taken.lock().expect("lock").push(step);
        self.stop_here(step, Moment::After).await;
        Some(result)
    }

    async fn stop_here(&self, step: &'static str, moment: Moment) {
        let planned = self
            .stop
            .lock()
            .expect("lock")
            .take_if(|planned| *planned == (step, moment));
        if planned.is_some() {
            self.stopped.notify_one();
            std::future::pending::<()>().await;
        }
    }
}
