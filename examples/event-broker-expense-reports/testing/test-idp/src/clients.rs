//! What the token endpoint records and is told about clients.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The lifetime of a client token unless a test sets another.
const DEFAULT_CLIENT_TOKEN_LIFETIME: Duration = Duration::from_secs(300);

#[derive(Debug)]
struct State {
    requests: HashMap<String, usize>,
    refused: HashSet<String>,
    stalled: HashSet<String>,
    token_lifetime: Duration,
}

/// Token requests per client, the clients a test refuses or stalls, and the
/// lifetime of the tokens the endpoint issues.
///
/// Shared by the test and the connection tasks. Every method takes the lock
/// for one read or write and never across an await.
#[derive(Debug)]
pub struct Clients {
    state: Mutex<State>,
}

impl Clients {
    /// No requests, no refused or stalled clients, 300 s token lifetime.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            state: Mutex::new(State {
                requests: HashMap::new(),
                refused: HashSet::new(),
                stalled: HashSet::new(),
                token_lifetime: DEFAULT_CLIENT_TOKEN_LIFETIME,
            }),
        }
    }

    /// Count one token request that named `client_id`.
    pub fn record_request(&self, client_id: &str) {
        *self
            .lock()
            .requests
            .entry(client_id.to_owned())
            .or_default() += 1;
    }

    /// Token requests that named `client_id`, whatever their outcome.
    #[must_use]
    pub fn requests(&self, client_id: &str) -> usize {
        self.lock().requests.get(client_id).copied().unwrap_or(0)
    }

    /// Answer 401 to every later token request of `client_id`.
    pub fn refuse(&self, client_id: &str) {
        self.lock().refused.insert(client_id.to_owned());
    }

    /// Answer every later token request of `client_id` again, as before
    /// [`Self::refuse`].
    pub fn accept(&self, client_id: &str) {
        self.lock().refused.remove(client_id);
    }

    /// Whether a test refused `client_id`.
    #[must_use]
    pub fn is_refused(&self, client_id: &str) -> bool {
        self.lock().refused.contains(client_id)
    }

    /// Count every later token request of `client_id` and never answer it.
    pub fn stall(&self, client_id: &str) {
        self.lock().stalled.insert(client_id.to_owned());
    }

    /// Whether a test stalled `client_id`.
    #[must_use]
    pub fn is_stalled(&self, client_id: &str) -> bool {
        self.lock().stalled.contains(client_id)
    }

    /// Set the lifetime of the tokens issued from now on.
    pub fn set_token_lifetime(&self, lifetime: Duration) {
        self.lock().token_lifetime = lifetime;
    }

    /// The lifetime of the tokens the endpoint issues.
    #[must_use]
    pub fn token_lifetime(&self) -> Duration {
        self.lock().token_lifetime
    }

    /// A panic in a test thread poisons the lock; the counters stay usable.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
