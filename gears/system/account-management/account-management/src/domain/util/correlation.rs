//! The `x-request-id` of the request, as AM keeps it.

/// The longest request id that is kept.
const MAX_CHARS: usize = 128;

/// The `x-request-id` of the current request, for whatever AM stores or audits.
///
/// The client chooses the header, and the gateway passes it on as it is. So an id
/// of more than 128 characters, or one with anything else than visible ASCII
/// characters, counts as none. Cutting it would leave an id that nobody knows.
#[must_use]
pub fn correlation_id() -> Option<String> {
    toolkit::api::current_request_id().filter(|id| is_usable(id))
}

fn is_usable(id: &str) -> bool {
    // One byte per character, because everything else is refused.
    (1..=MAX_CHARS).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_graphic())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "correlation_tests.rs"]
mod correlation_tests;
