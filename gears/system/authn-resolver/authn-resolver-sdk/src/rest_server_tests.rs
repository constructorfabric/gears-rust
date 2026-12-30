#![allow(clippy::unwrap_used)]

use super::{AUTHENTICATION_REQUEST_ENVELOPE_BYTES, MAX_AUTHENTICATION_REQUEST_BYTES};
use crate::{AuthenticationRequest, MAX_PRESENTED_TOKEN_BYTES};

/// The JSON budget is exact for the worst accepted request: every token byte
/// escapes and `fresh` is `false`.
#[test]
fn the_request_budget_is_the_worst_accepted_request() {
    for byte in ["\"", "\\"] {
        for fresh in [false, true] {
            let request = AuthenticationRequest::new(byte.repeat(MAX_PRESENTED_TOKEN_BYTES))
                .with_fresh(fresh);
            assert!(!request.breaks_bearer_rule());

            let body = serde_json::to_vec(&request).unwrap().len();

            if fresh {
                assert!(body < MAX_AUTHENTICATION_REQUEST_BYTES, "{byte}: {body}");
            } else {
                assert_eq!(body, MAX_AUTHENTICATION_REQUEST_BYTES, "{byte}");
            }
        }
    }
    assert_eq!(MAX_AUTHENTICATION_REQUEST_BYTES, 32_801);
    let envelope = serde_json::to_vec(&AuthenticationRequest::new("")).unwrap();
    assert_eq!(envelope.len(), AUTHENTICATION_REQUEST_ENVELOPE_BYTES);
}
