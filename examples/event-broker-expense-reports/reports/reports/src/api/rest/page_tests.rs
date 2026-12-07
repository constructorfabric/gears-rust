//! The page's two files as the api answers them: the bytes on disk with
//! their content types, and a file that cannot be read.

use std::io::ErrorKind;
use std::sync::Arc;

use axum::Extension;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tempfile::TempDir;

use super::{PageFile, PageFiles, get_app_js, get_index};

const INDEX: &str = "<!doctype html><title>page fixture</title><script src=\"/app.js\"></script>";

const APP_JS: &str = "document.title = \"page fixture\";";

/// The most bytes an answer's body is read to: more than either fixture.
const BODY_LIMIT: usize = 1024;

/// An empty directory, removed with the value.
fn page_dir() -> TempDir {
    tempfile::tempdir().unwrap_or_else(|error| panic!("create the page directory: {error}"))
}

/// `response`'s status, every header as text and its whole body.
async fn answer_of(response: Response) -> (StatusCode, Vec<(String, String)>, Vec<u8>) {
    let (parts, body) = response.into_parts();
    let headers = parts
        .headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let body = to_bytes(body, BODY_LIMIT)
        .await
        .unwrap_or_else(|error| panic!("read the answer's body: {error}"));
    (parts.status, headers, body.to_vec())
}

/// `GET /` answers `index.html` and `GET /app.js` answers `app.js`, each
/// with its bytes as they are on disk and its content type.
#[tokio::test]
async fn the_page_files_are_answered_with_their_bytes_and_content_types() {
    let dir = page_dir();
    std::fs::write(dir.path().join("index.html"), INDEX)
        .unwrap_or_else(|error| panic!("write index.html: {error}"));
    std::fs::write(dir.path().join("app.js"), APP_JS)
        .unwrap_or_else(|error| panic!("write app.js: {error}"));
    let files = Arc::new(PageFiles::new(dir.path()));

    let index = answer_of(
        get_index(Extension(Arc::clone(&files)))
            .await
            .into_response(),
    )
    .await;
    let app_js = answer_of(get_app_js(Extension(files)).await.into_response()).await;

    assert_eq!(
        index,
        (
            StatusCode::OK,
            vec![(
                "content-type".to_owned(),
                "text/html; charset=utf-8".to_owned()
            )],
            INDEX.as_bytes().to_vec(),
        )
    );
    assert_eq!(
        app_js,
        (
            StatusCode::OK,
            vec![(
                "content-type".to_owned(),
                "text/javascript; charset=utf-8".to_owned()
            )],
            APP_JS.as_bytes().to_vec(),
        )
    );
}

/// A directory without the page's files gives, for each file, a page error
/// that names that file and carries the read's own error.
#[tokio::test]
async fn a_page_file_that_cannot_be_read_is_a_page_error_naming_the_file() {
    let dir = page_dir();
    let files = PageFiles::new(dir.path());

    for (file, name) in [(PageFile::Index, "index.html"), (PageFile::AppJs, "app.js")] {
        let read = files.read(file).await;
        let Err(error) = read else {
            panic!("{name} must not be read from an empty directory, read: {read:?}");
        };
        assert_eq!(
            (error.file(), error.source.kind(), error.to_string()),
            (
                file,
                ErrorKind::NotFound,
                format!("{name} cannot be read: {}", error.source)
            )
        );
    }
}
