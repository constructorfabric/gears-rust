//! `Json<T>` - a drop-in `axum::Json<T>` replacement, usable as both a
//! request extractor and a response body, whose extraction failures render
//! as `application/problem+json` (RFC 9457 `Problem`) instead of axum's
//! default plain-text rejection body.
//!
//! `axum::Json<T>`'s `FromRequest` impl resolves and, on failure, calls
//! `.into_response()` on its own `JsonRejection` directly - inside axum's
//! generated `Handler::call`, before the handler body ever runs. No
//! handler-level `CanonicalError` conversion is ever in the loop for a
//! malformed body. `Json<T>` closes that gap by making the extractor's own
//! `Rejection` a `CanonicalError`.
//!
//! `IntoResponse` and `From<T>` delegate to `axum::Json`'s own impls, so the
//! common `Json(body): Json<Req> -> ... -> Json(resp)` handler shape
//! compiles unchanged when swapping the import from `axum::Json` to this
//! type.

use axum::Json as AxumJson;
use axum::extract::{FromRequest, Request};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use toolkit_canonical_errors::CanonicalError;

use super::error::json_rejection_to_canonical;

/// Apply `.layer(axum::Extension(RedactJsonErrors))` to routes that accept
/// secrets. [`Json`] then uses fixed rejection descriptions, preserving the
/// HTTP status and reason code without quoting input values or field names.
/// This only affects extraction errors from the `ToolKit` JSON extractor.
#[derive(Debug, Clone, Copy)]
pub struct RedactJsonErrors;

/// Drop-in replacement for `axum::Json<T>` as a handler parameter or
/// response body. Extraction success and response serialization are
/// identical to `axum::Json<T>`; extraction failure produces a
/// `CanonicalError` (rendered as `Problem` by its existing `IntoResponse`
/// impl) instead of `JsonRejection`'s plain-text body.
/// By default the description includes parser details. Use [`RedactJsonErrors`]
/// on routes whose request bodies may contain credentials.
#[derive(Debug, Clone, Copy, Default)]
pub struct Json<T>(pub T);

impl<T, S> FromRequest<S> for Json<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = CanonicalError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let redact = req.extensions().get::<RedactJsonErrors>().is_some();
        match AxumJson::<T>::from_request(req, state).await {
            Ok(AxumJson(value)) => Ok(Self(value)),
            Err(rejection) => Err(json_rejection_to_canonical(&rejection, redact)),
        }
    }
}

impl<T> From<T> for Json<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        AxumJson(self.0).into_response()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "json_tests.rs"]
mod tests;
