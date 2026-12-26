//! Load at a fixed rate that does not wait for the answers.
//!
//! A client that asks again only after it has an answer asks less while the
//! server is slow, and so it measures the slow moments too rarely. Here the
//! moment of every call is planned before the first one starts, and the latency
//! counts from that moment. A call that had to wait because the calls before it
//! were slow shows that wait.

use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::runtime::Handle;

/// A thread that sleeps longer wakes up too late for a planned moment. So the
/// last part of the time is spent awake.
const SHORTEST_SLEEP: Duration = Duration::from_millis(1);

/// A call that has ended.
pub struct Call<T> {
    /// From the planned moment to the start. It is large when this program, and
    /// not the server, is too slow.
    pub delay: Duration,
    /// From the planned moment to the end.
    pub latency: Duration,
    /// The end, counted from the first planned moment.
    pub ended: Duration,
    pub result: T,
}

impl<T> Call<T> {
    /// The same call with another result, or the error of `change`.
    pub fn try_map<U>(self, change: impl FnOnce(T) -> Result<U>) -> Result<Call<U>> {
        Ok(Call {
            delay: self.delay,
            latency: self.latency,
            ended: self.ended,
            result: change(self.result)?,
        })
    }
}

/// Start `rate` calls per second for the time of `window`, and wait for all of
/// them. `call` gets the number of the call.
pub async fn offer<T, F>(
    rate: u32,
    window: Duration,
    call: impl Fn(usize) -> F + Send + 'static,
) -> Result<Vec<Call<T>>>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let runtime = Handle::current();
    let calls = planned_calls(rate, window);
    // A thread of its own: the timers of the runtime are exact to a millisecond,
    // which is more than many answers take.
    let started = tokio::task::spawn_blocking(move || {
        let begin = Instant::now() + Duration::from_millis(10);
        let calls = (0..calls).map(|number| {
            let planned = begin + Duration::from_secs(1) * number / rate;
            let work = call(number as usize);
            wait_until(planned);
            runtime.spawn(async move {
                let delay = planned.elapsed();
                let result = work.await;
                Call {
                    delay,
                    latency: planned.elapsed(),
                    ended: begin.elapsed(),
                    result,
                }
            })
        });
        calls.collect::<Vec<_>>()
    });
    let mut ended = Vec::new();
    for call in started.await? {
        ended.push(call.await?);
    }
    Ok(ended)
}

/// The number of calls that start in the time of `window`.
pub fn planned_calls(rate: u32, window: Duration) -> u32 {
    let calls = window.as_millis() * u128::from(rate);
    u32::try_from(calls.div_ceil(1000)).unwrap_or(u32::MAX)
}

fn wait_until(moment: Instant) {
    loop {
        let left = moment.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        // Some systems wake a thread up the later the longer it sleeps.
        if left > SHORTEST_SLEEP {
            std::thread::sleep(left.div_f64(2.0));
        } else {
            std::hint::spin_loop();
        }
    }
}
