//! The stages of the test, and their numbers.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// What all clients do together. Every client ends a stage before the suite starts the next one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Connect,
    Wait,
    Deliver,
    Finish,
    Create,
    Claim,
    Start,
    Progress,
    Heartbeat,
    Complete,
    Disconnect,
}

pub const STAGES: [(Stage, &str); 11] = [
    (Stage::Connect, "connect"),
    (Stage::Wait, "wait"),
    (Stage::Deliver, "deliver"),
    (Stage::Finish, "finish"),
    (Stage::Create, "create"),
    (Stage::Claim, "claim"),
    (Stage::Start, "start"),
    (Stage::Progress, "progress"),
    (Stage::Heartbeat, "heartbeat"),
    (Stage::Complete, "complete"),
    (Stage::Disconnect, "disconnect"),
];

/// How a client ended a stage.
pub enum End {
    /// The time from the start of the stage, and the time of the one request that did it.
    Done { whole: Duration, request: Duration },
    /// The time of the stage was over.
    Late,
    /// An earlier stage failed for this client, so it had nothing to do.
    Skipped,
}

#[derive(Default)]
pub struct Numbers {
    /// Microseconds since 1970: the first request, and the last good answer.
    begin: u64,
    end: u64,
    /// Clients that ended the stage, in any way.
    pub ended: u64,
    late: u64,
    skipped: u64,
    /// Answers that told the client to come back later.
    pub refused: u64,
    /// Claims without a task.
    pub empty: u64,
    /// Claims that the server held for the whole time that the client asked for.
    pub held: u64,
    pub errors: BTreeMap<String, u64>,
    /// In microseconds, one for each client that did its work. A process has some 10,000 clients, so nothing must be
    /// rounded to the buckets of a histogram.
    whole: Vec<u32>,
    request: Vec<u32>,
}

static NUMBERS: [Mutex<Numbers>; STAGES.len()] = [const {
    Mutex::new(Numbers {
        begin: 0,
        end: 0,
        ended: 0,
        late: 0,
        skipped: 0,
        refused: 0,
        empty: 0,
        held: 0,
        errors: BTreeMap::new(),
        whole: Vec::new(),
        request: Vec::new(),
    })
}; STAGES.len()];

/// Connections that are open now.
pub static CONNECTED: AtomicI64 = AtomicI64::new(0);

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_micros() as u64)
}

fn micros(time: Duration) -> u32 {
    u32::try_from(time.as_micros()).unwrap_or(u32::MAX)
}

pub fn numbers(stage: Stage) -> MutexGuard<'static, Numbers> {
    NUMBERS[stage as usize]
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl Numbers {
    pub fn begin(&mut self) {
        if self.begin == 0 {
            self.begin = now_micros();
        }
    }

    /// The work begins only now: the clients of the stage `deliver` wait for the first task.
    pub fn begin_now(&mut self) {
        self.begin = now_micros();
    }

    pub fn end(&mut self, end: End) {
        self.ended += 1;
        match end {
            End::Done { whole, request } => {
                self.end = now_micros();
                self.whole.push(micros(whole));
                self.request.push(micros(request));
            }
            End::Late => self.late += 1,
            End::Skipped => self.skipped += 1,
        }
    }

    /// One more request of a client that has not ended the stage yet.
    pub fn request(&mut self, request: Duration) {
        self.request.push(micros(request));
    }

    /// Counts an error. Returns true for the first ones: they go to the log.
    pub fn error(&mut self, kind: &str) -> bool {
        let count = self.errors.entry(kind.to_owned()).or_default();
        *count += 1;
        *count <= 3
    }

    pub fn json(&self) -> String {
        let list = |times: &[u32]| {
            let mut text = String::with_capacity(times.len() * 8);
            for (at, time) in times.iter().enumerate() {
                let _ = write!(text, "{}{time}", if at > 0 { "," } else { "" });
            }
            text
        };
        let errors: Vec<String> = self
            .errors
            .iter()
            .map(|(kind, count)| format!("\"{kind}\":{count}"))
            .collect();
        format!(
            "{{\"begin_us\":{},\"end_us\":{},\"late\":{},\"skipped\":{},\"refused\":{},\"empty\":{},\"held\":{},\"connected\":{},\
             \"errors\":{{{}}},\"whole_us\":[{}],\"request_us\":[{}]}}",
            self.begin,
            self.end,
            self.late,
            self.skipped,
            self.refused,
            self.empty,
            self.held,
            CONNECTED.load(Relaxed),
            errors.join(","),
            list(&self.whole),
            list(&self.request),
        )
    }
}
