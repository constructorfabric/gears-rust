//! The secrets the tests plant in the processes, behind [`super`].

use event_broker_expense_reports_test_idp::Persona;
use serde_json::Value;

/// What every redacted copy holds in place of a secret.
pub const REDACTED: &str = "[REDACTED]";

/// The platform secret every process of a test shares.
pub const PLATFORM_SECRET: &str = "pT7kQ2vX9mLr4wZs8nB3cYh6";

/// A secret no process accepts.
pub const WRONG_SECRET: &str = "wR0ngS3cr3tX7qL2mN9vB4kZ";

/// The worker client secrets, set only on worker processes, as the `TestIdp` accepts them.
pub const WORKER_A_SECRET: &str = match Persona::WorkerA.client_secret() {
    Some(secret) => secret,
    None => panic!("WorkerA has a client secret"),
};
pub const WORKER_B_SECRET: &str = match Persona::WorkerB.client_secret() {
    Some(secret) => secret,
    None => panic!("WorkerB has a client secret"),
};

/// Every secret above. The lines, events, response bodies and registry entities
/// a test compares, and every printed copy of a process's whole output, have
/// every one of them redacted, whichever process received it: a test sends
/// some of them to another process (a wrong secret to flight-control, a wrong
/// token to the policy), which may write them out or answer with them.
pub const PLANTED: [&str; 4] = [
    PLATFORM_SECRET,
    WRONG_SECRET,
    WORKER_A_SECRET,
    WORKER_B_SECRET,
];

/// `text` with each of [`PLANTED`] replaced by [`REDACTED`]: the copy tests
/// compare and print of anything a process or a response wrote. The one place
/// that applies [`PLANTED`].
pub fn redact(text: &str) -> String {
    PLANTED.iter().fold(text.to_owned(), |text, secret| {
        text.replace(secret, REDACTED)
    })
}

/// `value` with each of [`PLANTED`] replaced by [`REDACTED`] in its JSON text
/// ([`redact`]), parsed back: the copy tests compare and print of a document a
/// response carried. The text stays valid JSON: every planted secret is ASCII
/// letters and digits and starts with neither a JSON escape letter nor a hex
/// digit, so a match never starts inside an escape, and [`REDACTED`] holds no
/// quote or backslash.
///
/// # Panics
///
/// Panics if the redacted text does not parse, naming no value.
pub fn redact_json(value: &Value) -> Value {
    let Ok(redacted) = serde_json::from_str(&redact(&value.to_string())) else {
        panic!("a redacted JSON document no longer parses");
    };
    redacted
}

/// The body of `response` with each of [`PLANTED`] replaced by [`REDACTED`]
/// ([`redact`]), parsed as JSON: the copy tests compare and print of a
/// response body. `None` if the body cannot be read or is not JSON.
pub async fn json_body(response: reqwest::Response) -> Option<Value> {
    let text = response.text().await.ok()?;
    serde_json::from_str(&redact(&text)).ok()
}

/// No line either process wrote holds `secret`. A failure names how many lines
/// hold it and their 1-based numbers, never their text.
pub fn assert_never_logged(secret: &str, lines: &[String]) {
    let leaked: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains(secret))
        .map(|(index, _)| index + 1)
        .collect();
    assert!(
        leaked.is_empty(),
        "{} line(s) hold the secret, at line numbers {leaked:?}",
        leaked.len()
    );
}
