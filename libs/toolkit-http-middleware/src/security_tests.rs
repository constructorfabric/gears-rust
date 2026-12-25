use super::*;
use secrecy::ExposeSecret;

#[test]
fn extract_missing_header() {
    let headers = HeaderMap::new();
    assert_eq!(
        extract_bearer_http(&headers).unwrap_err(),
        SecurityContextHttpError::MissingAuthHeader
    );
}

#[test]
fn extract_case_insensitive_scheme() {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("bEaReR my-token"));
    assert_eq!(
        extract_bearer_http(&headers).unwrap().expose_secret(),
        "my-token"
    );
}

#[test]
fn extract_trims_surrounding_whitespace() {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("  Bearer   my-token  "),
    );
    assert_eq!(
        extract_bearer_http(&headers).unwrap().expose_secret(),
        "my-token"
    );
}

#[test]
fn extract_wrong_scheme() {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Basic dXNlcjpwYXNz"),
    );
    assert_eq!(
        extract_bearer_http(&headers).unwrap_err(),
        SecurityContextHttpError::InvalidAuthHeader
    );
}

#[test]
fn extract_no_separator() {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer"));
    assert_eq!(
        extract_bearer_http(&headers).unwrap_err(),
        SecurityContextHttpError::InvalidAuthHeader
    );
}

#[test]
fn extract_empty_token() {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer    "));
    assert_eq!(
        extract_bearer_http(&headers).unwrap_err(),
        SecurityContextHttpError::EmptyToken
    );
}

#[test]
fn extract_bearer_extracts_token() {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer header.payload.signature"),
    );
    assert_eq!(
        extract_bearer_http(&headers).unwrap().expose_secret(),
        "header.payload.signature"
    );
}

#[test]
fn extract_rejects_duplicate_authorization() {
    let mut headers = HeaderMap::new();
    headers.append(AUTHORIZATION, HeaderValue::from_static("Bearer token-a"));
    headers.append(AUTHORIZATION, HeaderValue::from_static("Bearer token-b"));
    assert_eq!(
        extract_bearer_http(&headers).unwrap_err(),
        SecurityContextHttpError::InvalidAuthHeader
    );
}

#[test]
fn extract_internal_token_extracts_token() {
    let mut headers = HeaderMap::new();
    headers.insert(
        INTERNAL_TOKEN_HEADER,
        HeaderValue::from_static("sa.jwt.token"),
    );
    assert_eq!(
        extract_internal_token_http(&headers)
            .unwrap()
            .expose_secret(),
        "sa.jwt.token"
    );
}

#[test]
fn extract_internal_token_missing_header() {
    let headers = HeaderMap::new();
    assert_eq!(
        extract_internal_token_http(&headers).unwrap_err(),
        InternalTokenHttpError::MissingHeader
    );
}

#[test]
fn extract_internal_token_trims_whitespace() {
    let mut headers = HeaderMap::new();
    headers.insert(INTERNAL_TOKEN_HEADER, HeaderValue::from_static("  tok  "));
    assert_eq!(
        extract_internal_token_http(&headers)
            .unwrap()
            .expose_secret(),
        "tok"
    );
}

#[test]
fn extract_internal_token_empty() {
    let mut headers = HeaderMap::new();
    headers.insert(INTERNAL_TOKEN_HEADER, HeaderValue::from_static("   "));
    assert_eq!(
        extract_internal_token_http(&headers).unwrap_err(),
        InternalTokenHttpError::EmptyToken
    );
}

#[test]
fn extract_internal_token_rejects_duplicates() {
    let mut headers = HeaderMap::new();
    headers.append(INTERNAL_TOKEN_HEADER, HeaderValue::from_static("tok-a"));
    headers.append(INTERNAL_TOKEN_HEADER, HeaderValue::from_static("tok-b"));
    assert_eq!(
        extract_internal_token_http(&headers).unwrap_err(),
        InternalTokenHttpError::InvalidHeader
    );
}

#[test]
fn extract_credential_header_accepts_one_plain_token() {
    let extract = |values: &[&[u8]]| {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-api-key", HeaderValue::from_bytes(value).unwrap());
        }
        extract_credential_header(&headers, CredentialHeader::XApiKey)
            .map(|token| token.map(|token| token.expose_secret().to_owned()))
    };
    assert_eq!(extract(&[]), Ok(None));
    assert_eq!(extract(&[b"  key  "]), Ok(Some("key".to_owned())));
    let refused: [&[&[u8]]; 5] = [
        &[b""],
        &[b"  "],
        &[b"a\tb"],
        &[b"n\xf6n-ascii"],
        &[b"key", b"key"],
    ];
    for values in refused {
        assert_eq!(extract(values), Err(InvalidCredentialHeader), "{values:?}");
    }
}
