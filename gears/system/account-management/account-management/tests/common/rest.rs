//! Requests to the test router about user groups and their members, and the
//! answers.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

use super::response_body;

pub const REPLAYED: HeaderName = HeaderName::from_static("idempotency-replayed");

pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
}

impl Answer {
    #[track_caller]
    pub fn expect(self, status: StatusCode) -> Self {
        assert_eq!(self.status, status, "{}", self.body);
        self
    }

    #[track_caller]
    pub fn header(&self, name: &HeaderName) -> &str {
        self.headers
            .get(name)
            .unwrap_or_else(|| panic!("no {name} in {:?}", self.headers))
            .to_str()
            .expect("ASCII")
    }

    #[track_caller]
    pub fn items(&self) -> &[Value] {
        self.body["items"]
            .as_array()
            .unwrap_or_else(|| panic!("no page: {} {}", self.status, self.body))
    }

    pub fn next_cursor(&self) -> Option<&str> {
        self.body["page_info"]["next_cursor"].as_str()
    }

    /// The body with every occurrence of the id the caller sent replaced, so
    /// that two refusals can be compared.
    pub fn shape(&self, id: Uuid) -> String {
        self.body.to_string().replace(&id.to_string(), "<id>")
    }
}

pub async fn send(router: &Router, request: Request<Body>) -> Answer {
    let response = router.clone().oneshot(request).await.expect("router");
    Answer {
        status: response.status(),
        headers: response.headers().clone(),
        body: response_body(response).await,
    }
}

/// `request` with one `Idempotency-Key` header line per value.
pub fn keyed(mut request: Request<Body>, keys: &[&[u8]]) -> Request<Body> {
    for key in keys {
        let key = HeaderValue::from_bytes(key).expect("header value");
        request.headers_mut().append("Idempotency-Key", key);
    }
    request
}

/// `text` as a value in a query string.
pub fn encoded(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
}
