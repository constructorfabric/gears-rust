//! `GET /` and `GET /app.js`: the page's two files, read from the configured
//! page directory on each request and served without a token.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Router};
use toolkit::api::OpenApiRegistry;
use toolkit::api::canonical_prelude::ApiResult;
use toolkit::api::operation_builder::OperationBuilder;

use super::routes::API_TAG;

/// One of the page's two files. The routes name each by a fixed path, so no
/// part of a request reaches the file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageFile {
    /// `index.html`, answered at `GET /`.
    Index,
    /// `app.js`, the script `index.html` loads, answered at `GET /app.js`.
    AppJs,
}

impl PageFile {
    /// The file's name in the page directory.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Index => "index.html",
            Self::AppJs => "app.js",
        }
    }

    /// The `Content-Type` the file is answered with.
    fn content_type(self) -> &'static str {
        match self {
            Self::Index => "text/html; charset=utf-8",
            Self::AppJs => "text/javascript; charset=utf-8",
        }
    }
}

/// Reads the page's two files from their directory.
#[derive(Debug)]
pub struct PageFiles {
    dir: PathBuf,
}

impl PageFiles {
    /// The page's files in `dir`. Nothing is read until a file is asked for.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    /// `file`'s bytes as they are on disk now.
    ///
    /// # Errors
    ///
    /// [`PageError`] naming `file` when it cannot be read.
    pub async fn read(&self, file: PageFile) -> Result<Vec<u8>, PageError> {
        tokio::fs::read(self.dir.join(file.name()))
            .await
            .map_err(|source| PageError::new(file, source))
    }

    /// 200 with `file`'s bytes and its content type.
    async fn answer(&self, file: PageFile) -> Result<Response, PageError> {
        let bytes = self.read(file).await?;
        Ok(([(CONTENT_TYPE, file.content_type())], bytes).into_response())
    }
}

/// A page file the api cannot read: a fault of the deployment, which placed
/// no readable file in the page directory.
#[derive(Debug, thiserror::Error)]
#[error("{} cannot be read: {source}", .file.name())]
pub struct PageError {
    file: PageFile,
    source: io::Error,
}

impl PageError {
    /// `file` could not be read, for `source`.
    #[must_use]
    pub fn new(file: PageFile, source: io::Error) -> Self {
        Self { file, source }
    }

    /// The file that could not be read.
    #[must_use]
    pub fn file(&self) -> PageFile {
        self.file
    }

    /// Why it could not be read.
    #[must_use]
    pub fn read_error(&self) -> &io::Error {
        &self.source
    }
}

/// Answers 200 with `index.html`.
pub async fn get_index(Extension(files): Extension<Arc<PageFiles>>) -> ApiResult<Response> {
    Ok(files.answer(PageFile::Index).await?)
}

/// Answers 200 with `app.js`.
pub async fn get_app_js(Extension(files): Extension<Arc<PageFiles>>) -> ApiResult<Response> {
    Ok(files.answer(PageFile::AppJs).await?)
}

/// Adds the page's two routes to `router`, each anonymous;
/// [`super::register_routes`] layers the [`PageFiles`] their handlers read.
///
/// The page is served at the site root, outside the versioned api, so these
/// two paths carry no service name or version.
#[allow(unknown_lints)]
#[allow(de0801_api_endpoint_version)]
pub fn register_page_routes(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    let router = OperationBuilder::get("/")
        .operation_id("reports.get_page")
        .summary("Read the page")
        .description(
            "Answers the page's `index.html`, read from the page directory on each request. \
             Served without a token, since the page loads before any user signed in.",
        )
        .tag(API_TAG)
        .anonymous()
        .handler(get_index)
        .html_response(StatusCode::OK, "The page's index.html")
        .error_500(openapi)
        // The listener's request deadline (`oop_http.request_limits`).
        .error_504(openapi)
        .register(router, openapi);
    OperationBuilder::get("/app.js")
        .operation_id("reports.get_page_script")
        .summary("Read the page's script")
        .description(
            "Answers the page's `app.js`, the script `index.html` loads, read from the page \
             directory on each request. Served without a token, since the page loads before \
             any user signed in.",
        )
        .tag(API_TAG)
        .anonymous()
        .handler(get_app_js)
        .text_response(StatusCode::OK, "The page's app.js", "text/javascript")
        .error_500(openapi)
        // The listener's request deadline (`oop_http.request_limits`).
        .error_504(openapi)
        .register(router, openapi)
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod page_tests;
