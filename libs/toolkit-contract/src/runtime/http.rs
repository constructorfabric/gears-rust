//! HTTP helpers shared by the generated REST client codegen.
//!
//! These are intentionally low-level and provider-agnostic so that the macro
//! output stays small and the helpers can be unit-tested in isolation.

use bytes::Bytes;
use futures_core::Stream;
use http_body::Body;
use http_body_util::BodyStream;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use toolkit_canonical_errors::Problem;
use toolkit_http::RequestBuilder;

use crate::ir::binding::{HttpFieldBinding, HttpMethod, HttpMethodBindingIr};
use crate::runtime::config::InternalTokenProvider;
use crate::runtime::transport_error::TransportError;

// RFC 3986 path-segment encode set: encode everything except unreserved
// characters (`A-Z a-z 0-9 - . _ ~`).
const PATH_SEGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// Adapt any `http_body::Body` into a `Stream<Item = Result<Bytes, E>>` of
/// data frames, dropping trailers.
///
/// `toolkit_http::HttpResponse::into_body()` returns a `ResponseBody` that
/// implements [`http_body::Body`] but the SSE parser
/// ([`crate::runtime::sse::parse_sse_stream_with_id`]) expects a flat
/// `Stream` of byte chunks. SSE has no use for trailers, so non-data frames
/// are simply skipped.
pub fn body_to_byte_stream<B>(body: B) -> impl Stream<Item = Result<Bytes, B::Error>> + Send
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Send + 'static,
{
    use futures_util::StreamExt as _;
    BodyStream::new(body).filter_map(|frame_res| async move {
        match frame_res {
            Ok(frame) => frame.into_data().ok().map(Ok),
            Err(e) => Some(Err(e)),
        }
    })
}

/// Maximum error-body prefix buffered when classifying a non-success streaming
/// open. The body only feeds a diagnostic — an RFC 9457 [`Problem`], or a
/// truncated `HttpStatus.body` — so a short prefix is all it is ever used for,
/// mirroring toolkit-http's own `ERROR_BODY_PREVIEW_LIMIT`.
pub(crate) const ERROR_BODY_PREVIEW_LIMIT: usize = 8 * 1024;

/// Read at most [`ERROR_BODY_PREVIEW_LIMIT`] bytes of `body`'s data frames,
/// abandoning the rest of the body unread once the cap is reached.
///
/// The streaming open's error path needs only a short prefix to build its
/// diagnostic. `HttpResponse::bytes()` would instead buffer the whole body up
/// to the client's `max_body_size` (megabytes by default), so a peer could make
/// a failed open allocate far more than the message ever uses. Capping the read
/// itself — not merely truncating the resulting string — is what bounds that
/// allocation. A transport error encountered before the cap surfaces as `Err`.
pub(crate) async fn read_error_body_prefix<B>(body: B) -> Result<Bytes, B::Error>
where
    B: Body<Data = Bytes>,
{
    use http_body_util::BodyExt as _;

    let mut body = std::pin::pin!(body);
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < ERROR_BODY_PREVIEW_LIMIT {
        let Some(frame) = body.frame().await else {
            break;
        };
        if let Ok(data) = frame?.into_data() {
            let take = (ERROR_BODY_PREVIEW_LIMIT - buf.len()).min(data.len());
            buf.extend_from_slice(&data[..take]);
        }
    }
    Ok(Bytes::from(buf))
}

/// Build a fully-qualified URL by substituting path parameters and appending a
/// pre-encoded query string, returning [`TransportError`] on failure.
///
/// `fields` is expected to be a JSON object whose keys correspond to the
/// `field` names referenced by `method_binding.field_bindings`. Missing path
/// parameters yield [`TransportError::UrlBuild`].
///
/// `query` is the already-encoded query string (no leading `?`), produced by
/// [`crate::query::to_query_string`]. It arrives pre-encoded rather than as
/// structured data on purpose: the server decodes it with the same
/// `serde_html_form` codec, and routing it through this function's own
/// serializer is what previously let the two ends disagree on `Vec` and nested
/// shapes.
///
/// # Errors
/// Returns [`TransportError::UrlBuild`] when a required path parameter is missing,
/// null, empty or a dot segment (`.` or `..`), or when a referenced field is not
/// convertible to a string.
pub fn build_request_url(
    base_url: &str,
    base_path: &str,
    method_binding: &HttpMethodBindingIr,
    fields: &serde_json::Value,
    query: Option<&str>,
) -> Result<String, TransportError> {
    let mut path = method_binding.path_template.clone();

    for binding in &method_binding.field_bindings {
        match binding {
            HttpFieldBinding::Path { field, param } => {
                let value = field_as_string(fields, field)?.ok_or_else(|| {
                    TransportError::UrlBuild(format!(
                        "required path parameter '{field}' is missing or null"
                    ))
                })?;
                if value.is_empty() {
                    return Err(TransportError::UrlBuild(format!(
                        "required path parameter '{field}' is empty"
                    )));
                }
                // `.` and `..` are unreserved, so they would go out as dot
                // segments, which a normalizing proxy collapses
                // (`/tenants/t/accounts/..` becomes `/tenants/t`), sending the
                // request to another route. RFC 3986 treats `%2E` the same as
                // `.`, so encoding does not help: refuse them.
                if value == "." || value == ".." {
                    return Err(TransportError::UrlBuild(format!(
                        "path parameter '{field}' must not be a dot segment ('.' or '..')"
                    )));
                }
                let encoded = utf8_percent_encode(&value, PATH_SEGMENT).to_string();
                path = path.replace(&format!("{{{param}}}"), &encoded);
            }
            // Query values are encoded by the caller; the binding entry stays in
            // the IR for validation and spec generation.
            HttpFieldBinding::Query { .. } | HttpFieldBinding::Body => {}
        }
    }

    let base = base_url.trim_end_matches('/');
    let base_p = base_path.trim_end_matches('/');
    let mut url = format!("{base}{base_p}{path}");

    if let Some(q) = query.filter(|q| !q.is_empty()) {
        url.push('?');
        url.push_str(q);
    }

    Ok(url)
}

/// Attach the platform-plane credential from `provider` (if any) to a REST
/// [`RequestBuilder`] as the sensitive `X-ToolKit-Internal-Token` header.
///
/// The single audited REST emit point, shared by the unary-attempt closure and
/// the SSE reconnect factory (so both re-resolve per attempt and pick up
/// rotation). REST sibling of [`crate::grpc::attach_internal_token`]; both
/// delegate the attach policy to [`InternalTokenProvider::resolve_for_attach`].
pub fn attach_internal_token(
    builder: RequestBuilder,
    provider: Option<&InternalTokenProvider>,
    rpc: &str,
) -> RequestBuilder {
    match InternalTokenProvider::resolve_for_attach(provider, rpc) {
        Some(token) => builder.internal_token_auth(&token),
        None => builder,
    }
}

/// Map an HTTP method enum to [`http::Method`].
#[must_use]
pub fn to_http_method(method: HttpMethod) -> http::Method {
    match method {
        HttpMethod::Get => http::Method::GET,
        HttpMethod::Post => http::Method::POST,
        HttpMethod::Put => http::Method::PUT,
        HttpMethod::Patch => http::Method::PATCH,
        HttpMethod::Delete => http::Method::DELETE,
    }
}

/// Map a non-success HTTP response into a [`TransportError`].
///
/// Tries to parse the body as an RFC 9457 [`Problem`] envelope first,
/// falling back to [`TransportError::HttpStatus`] with a truncated body
/// excerpt for peers that don't speak the canonical-errors envelope.
///
/// `retry_after` is the parsed `Retry-After` header (see [`parse_retry_after`]);
/// it is attached to both the [`TransportError::Problem`] and the
/// [`TransportError::HttpStatus`] fallback so the retry loop honors a
/// server-advised backoff regardless of whether the peer speaks canonical
/// errors.
#[must_use]
pub fn map_http_error(
    status: u16,
    body: String,
    retry_after: Option<std::time::Duration>,
) -> TransportError {
    if let Ok(mut problem) = serde_json::from_str::<Problem>(&body) {
        // RFC 9457 §3.1 makes `status` advisory; if the peer omitted it,
        // the real response status is right here.
        // A canonical problem's own `status` stays authoritative: it carries
        // any transport override of its category. A body that does not
        // decode as one and claims another status than the response's is a
        // foreign or gateway JSON that contradicts its response: neither its
        // status nor its text decides anything. The response's real status
        // does, with fixed text in place of the body, since the fallback for
        // 401 / 403 / 404 / 409 puts the body in public fields.
        if let Some(claimed) = problem.status
            && claimed != status
            && toolkit_canonical_errors::CanonicalError::try_from(problem.clone()).is_err()
        {
            return TransportError::HttpStatus {
                status,
                body: format!("the response body claimed HTTP status {claimed}"),
                retry_after,
            };
        }
        problem.status.get_or_insert(status);
        return TransportError::Problem {
            problem: Box::new(problem),
            retry_after,
        };
    }
    TransportError::HttpStatus {
        status,
        body: truncate(body, 256),
        retry_after,
    }
}

/// Parse a `Retry-After` response header as a delta-seconds [`Duration`].
///
/// Only the numeric delta-seconds form is supported (the common case for
/// `429`/`503`); the HTTP-date form is ignored (returns `None`), as is a
/// missing or malformed header.
#[must_use]
pub fn parse_retry_after(headers: &http::HeaderMap) -> Option<std::time::Duration> {
    let raw = headers.get(http::header::RETRY_AFTER)?;
    let secs: u64 = raw.to_str().ok()?.trim().parse().ok()?;
    Some(std::time::Duration::from_secs(secs))
}

fn field_as_string(
    fields: &serde_json::Value,
    field_name: &str,
) -> Result<Option<String>, TransportError> {
    let Some(value) = fields.get(field_name) else {
        return Ok(None);
    };
    match value {
        serde_json::Value::String(s) => Ok(Some(s.clone())),
        serde_json::Value::Number(n) => Ok(Some(n.to_string())),
        serde_json::Value::Bool(b) => Ok(Some(b.to_string())),
        serde_json::Value::Null => Ok(None),
        _ => Err(TransportError::UrlBuild(format!(
            "field '{field_name}' has non-scalar type and cannot be embedded into the URL"
        ))),
    }
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        // `s` is a peer-controlled response body (arbitrary UTF-8); truncating
        // at a raw byte offset panics if `max` lands inside a multi-byte
        // character. Floor to the nearest char boundary at or below `max`.
        let cut = (0..=max)
            .rev()
            .find(|&i| s.is_char_boundary(i))
            .unwrap_or(0);
        s.truncate(cut);
        s.push('\u{2026}');
    }
    s
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::ir::binding::{HttpFieldBinding, HttpMethodBindingIr, StreamFraming};

    /// Build an `http_body::Body` whose data arrives across several frames, so
    /// the prefix reader is exercised on the cross-frame accumulation path (not
    /// just a single buffered chunk).
    fn framed_body(chunks: Vec<Vec<u8>>) -> impl http_body::Body<Data = Bytes, Error = String> {
        use http_body::Frame;
        let frames = chunks
            .into_iter()
            .map(|c| Ok::<_, String>(Frame::data(Bytes::from(c))));
        http_body_util::StreamBody::new(futures_util::stream::iter(frames))
    }

    #[tokio::test]
    async fn error_prefix_returns_a_short_body_intact() {
        let body = framed_body(vec![b"service ".to_vec(), b"unavailable".to_vec()]);
        let bytes = read_error_body_prefix(body).await.unwrap();
        assert_eq!(&bytes[..], b"service unavailable");
    }

    #[tokio::test]
    async fn error_prefix_caps_an_oversized_body_at_the_limit() {
        // Two frames that each fit under the cap but together exceed it: the
        // reader must stop at exactly ERROR_BODY_PREVIEW_LIMIT and abandon the
        // rest rather than buffering the whole body.
        let big = vec![b'x'; ERROR_BODY_PREVIEW_LIMIT];
        let body = framed_body(vec![big.clone(), big]);
        let bytes = read_error_body_prefix(body).await.unwrap();
        assert_eq!(bytes.len(), ERROR_BODY_PREVIEW_LIMIT);
    }

    fn binding(template: &str, fields: Vec<HttpFieldBinding>) -> HttpMethodBindingIr {
        HttpMethodBindingIr {
            method_name: "x".to_owned(),
            http_method: HttpMethod::Get,
            path_template: template.to_owned(),
            field_bindings: fields,
            retryable: false,
            streaming: false,
            stream_framing: StreamFraming::default(),
            optional: false,
        }
    }

    #[test]
    fn substitutes_path_param() {
        let b = binding(
            "/items/{id}",
            vec![HttpFieldBinding::Path {
                field: "id".into(),
                param: "id".into(),
            }],
        );
        let url = build_request_url(
            "https://x.example",
            "/api",
            &b,
            &serde_json::json!({ "id": "42" }),
            None,
        )
        .unwrap();
        assert_eq!(url, "https://x.example/api/items/42");
    }

    #[test]
    fn appends_the_encoded_query_string() {
        // The query arrives already encoded (by `crate::query::to_query_string`,
        // the same codec the server decodes with); this function only joins it
        // onto the URL.
        let b = binding(
            "/list",
            vec![HttpFieldBinding::Query {
                field: "filter".into(),
                param: "filter".into(),
            }],
        );
        let url = build_request_url(
            "https://x.example",
            "/api",
            &b,
            &serde_json::json!({}),
            Some("status=paid&currency=USD"),
        )
        .unwrap();
        assert_eq!(url, "https://x.example/api/list?status=paid&currency=USD");
    }

    #[test]
    fn omits_the_separator_for_an_empty_query() {
        let b = binding("/list", vec![]);
        for query in [None, Some("")] {
            let url = build_request_url(
                "https://x.example",
                "/api",
                &b,
                &serde_json::json!({}),
                query,
            )
            .unwrap();
            assert_eq!(url, "https://x.example/api/list", "query = {query:?}");
        }
    }

    #[test]
    fn maps_problem_envelope() {
        // Canonical RFC 9457 Problem (per docs/arch/errors/DESIGN.md §3.3).
        let body = serde_json::json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.internal.v1~",
            "title": "Internal",
            "status": 500,
            "detail": "broke",
            "context": {}
        })
        .to_string();
        let err = map_http_error(500, body, None);
        match err {
            TransportError::Problem { problem: p, .. } => {
                assert_eq!(p.status, Some(500));
                assert_eq!(p.detail, "broke");
                assert!(p.problem_type.contains("internal"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_body_that_contradicts_its_response_yields_to_the_response_status() {
        // A gateway's JSON, or a canonical type with a status its category
        // does not allow, that claims another status than the response: the
        // response's status decides the category and the retries, and the
        // body's text is dropped.
        let not_found = format!(
            "gts://{}",
            toolkit_canonical_errors::ProblemCategory::NotFound.gts_fragment()
        );
        for (status, body, transient) in [
            (
                429,
                serde_json::json!({ "status": 403, "detail": "secret" }),
                true,
            ),
            (
                500,
                serde_json::json!({ "status": 429, "detail": "secret" }),
                false,
            ),
            (
                403,
                serde_json::json!({ "status": 500, "detail": "secret" }),
                false,
            ),
            (
                429,
                serde_json::json!({ "type": not_found, "status": 500, "detail": "secret" }),
                true,
            ),
        ] {
            let retry_after = Some(std::time::Duration::from_secs(7));
            let err = map_http_error(status, body.to_string(), retry_after);
            assert_eq!(err.is_transient(), transient, "{status} {body}");
            let TransportError::HttpStatus {
                status: got,
                body: kept,
                retry_after: hint,
            } = err
            else {
                panic!("{status} {body}: expected HttpStatus, got {err:?}");
            };
            assert_eq!(got, status);
            assert!(!kept.contains("secret"), "{kept}");
            assert_eq!(hint, retry_after);
        }
    }

    #[test]
    fn a_canonical_problem_keeps_its_own_status() {
        // A canonical 503 behind a proxy that answered 504: the problem's own
        // status, which a category's transport override would also ride in,
        // is kept.
        let problem = Problem::from_error(
            &toolkit_canonical_errors::CanonicalError::service_unavailable().create(),
        )
        .unwrap();
        let body = serde_json::to_string(&problem).unwrap();
        let TransportError::Problem { problem: p, .. } = map_http_error(504, body, None) else {
            panic!("a canonical problem");
        };
        assert_eq!(p.status, Some(503));
    }

    #[test]
    fn maps_a_minimal_spec_compliant_problem_envelope() {
        // RFC 9457 §3.1 makes `detail` and `context` optional. A genuinely
        // foreign peer's Problem can omit both and still be fully
        // spec-compliant - it must still map to `TransportError::Problem`
        // (preserving the real `type`/`title`), not silently degrade to the
        // generic `HttpStatus` fallback meant for peers that don't speak the
        // canonical-errors envelope at all.
        let body = serde_json::json!({
            "type": "https://example.com/probs/out-of-credit",
            "title": "You do not have enough credit.",
            "status": 409
        })
        .to_string();
        let err = map_http_error(409, body, None);
        match err {
            TransportError::Problem { problem: p, .. } => {
                assert_eq!(p.problem_type, "https://example.com/probs/out-of-credit");
                assert_eq!(p.title, "You do not have enough credit.");
                assert_eq!(p.status, Some(409));
                assert_eq!(p.detail, "");
                assert_eq!(p.context, serde_json::json!({}));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn problem_envelope_carries_retry_after() {
        // A canonical `Problem` peer that also sends `Retry-After` must have the
        // advised delay threaded onto the `Problem` variant so the retry loop
        // honors it (M-16) — not just the non-canonical `HttpStatus` fallback.
        let body = serde_json::json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
            "title": "Service unavailable",
            "status": 503,
            "detail": "draining",
            "context": {}
        })
        .to_string();
        let err = map_http_error(503, body, Some(std::time::Duration::from_secs(2)));
        assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(2)));
        assert!(matches!(err, TransportError::Problem { .. }));
    }

    #[test]
    fn truncate_does_not_panic_on_multibyte_char_at_boundary() {
        // 255 ASCII bytes + a 3-byte UTF-8 char (é is 2 bytes; use a 3-byte
        // char to straddle byte 256 exactly) — a raw `s.truncate(256)` would
        // panic because byte 256 falls inside the multi-byte character.
        let body = format!("{}€", "a".repeat(255)); // '€' is 3 bytes (U+20AC)
        assert_eq!(body.len(), 258);
        let out = truncate(body, 256);
        // Truncated to the last valid boundary at or below 256 (255, since the
        // '€' starts at byte 255), with the ellipsis marker appended.
        assert_eq!(out, format!("{}\u{2026}", "a".repeat(255)));
    }

    #[test]
    fn falls_back_to_http_status_for_non_problem_body() {
        let err = map_http_error(503, "service unavailable".into(), None);
        match err {
            TransportError::HttpStatus { status, body, .. } => {
                assert_eq!(status, 503);
                assert!(body.contains("service unavailable"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_retry_after_delta_seconds() {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, "2".parse().unwrap());
        assert_eq!(
            parse_retry_after(&headers),
            Some(std::time::Duration::from_secs(2))
        );

        // HTTP-date form is ignored (unsupported), as is a missing header.
        let mut date = http::HeaderMap::new();
        date.insert(
            http::header::RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&date), None);
        assert_eq!(parse_retry_after(&http::HeaderMap::new()), None);
    }

    #[test]
    fn dot_segment_path_param_returns_url_build_error() {
        let b = binding(
            "/tenants/{tenant}/accounts/{id}",
            vec![
                HttpFieldBinding::Path {
                    field: "tenant".into(),
                    param: "tenant".into(),
                },
                HttpFieldBinding::Path {
                    field: "id".into(),
                    param: "id".into(),
                },
            ],
        );
        for dots in [".", ".."] {
            let err = build_request_url(
                "https://x.example",
                "/api",
                &b,
                &serde_json::json!({ "tenant": "t1", "id": dots }),
                None,
            )
            .unwrap_err();
            assert!(
                matches!(&err, TransportError::UrlBuild(m) if m.contains("dot segment")),
                "{dots}: {err:?}"
            );
        }
        // Dots inside a value are an ordinary segment.
        let url = build_request_url(
            "https://x.example",
            "/api",
            &b,
            &serde_json::json!({ "tenant": "t1", "id": "a..b" }),
            None,
        )
        .unwrap();
        assert_eq!(url, "https://x.example/api/tenants/t1/accounts/a..b");
    }

    #[test]
    fn missing_path_param_returns_url_build_error() {
        let b = binding(
            "/items/{id}",
            vec![HttpFieldBinding::Path {
                field: "id".into(),
                param: "id".into(),
            }],
        );
        let err = build_request_url(
            "https://x.example",
            "/api",
            &b,
            &serde_json::json!({}),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, TransportError::UrlBuild(_)));
    }
}
