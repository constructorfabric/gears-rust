//! `FileService` — control-plane business logic (create/presign, finalize/bind with
//! optimistic CAS, downloads, metadata, listing, versioning, delete). Content bytes never
//! flow through it; they move via `crate::domain::data_plane::DataPlaneService`.
//!
//! The impl is split across `create.rs`, `write.rs`, `read_ops.rs` and `backend.rs`;
//! shared types and the struct live here.

// Domain terms (ETag, If-Match, FileStorage, GET/PUT) recur throughout the docs.
#![allow(clippy::doc_markdown)]

use std::sync::Arc;

use time::OffsetDateTime;
use toolkit_gts::gts_id;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use crate::domain::audit::{AuditEntry, AuditOperation, FileEvent};
use crate::domain::authz::Authorizer;
use crate::domain::blob_cleanup::BlobCleaner;
use crate::domain::error::DomainError;
use crate::domain::ports::FileStorageMetricsPort;
use crate::infra::backend::BackendRegistry;
use crate::infra::external_clients::{QuotaClient, UsageDelta, UsageReporter};
use crate::infra::metrics::NoopMetrics;
use crate::infra::signed_url::{Claims, Issuer, MultipartClaims, Op, UploadConstraints};
use crate::infra::storage::Store;

mod backend;
mod create;
mod read_ops;
mod write;

/// Service-level configuration distilled from [`crate::config::FileStorageConfig`].
#[allow(unknown_lints, de0309_must_have_domain_model)]
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// Default TTL (seconds) of every signed URL; the issuer caps it at `max_url_ttl`.
    pub default_url_ttl_secs: i64,
    pub sidecar_base_url: String,
    pub default_page_size: u64,
    pub max_page_size: u64,
    /// Seconds an idempotency key is retained; afterwards a retry is a fresh request.
    pub idempotency_ttl_secs: u64,
}

/// Result of creating a file or presigning a new version: identity plus the
/// signed URL the client `PUT`s the bytes to.
#[allow(unknown_lints, de0309_must_have_domain_model)]
#[derive(Debug, Clone)]
pub struct UploadTicket {
    pub file_id: Uuid,
    pub version_id: Uuid,
    pub upload_url: String,
}

/// Outcome of the token-authenticated finalize callback; the sidecar surfaces it as `PUT`-response headers.
#[domain_model]
#[derive(Debug, Clone)]
pub struct FinalizeByTokenOutcome {
    /// `None`: no bind requested (manual mode), first call. `Some(Bound)`/`Some(Conflict)`: auto-bind
    /// token that won/lost the `content_id IS NULL` CAS. `Some(Manual)`: retry of a manual finalize
    /// on an `Available`, unbound version; handled like `None`.
    pub bind_state: Option<crate::domain::multipart::BindState>,
    /// Content ETag after a successful bind (`Bound` only).
    pub etag: Option<String>,
    /// Current content ETag on a lost CAS (`Conflict` only), for a manual rebind.
    pub current_etag: Option<String>,
}

/// Result of `download-url`: the signed URL plus the content ETag.
#[allow(unknown_lints, de0309_must_have_domain_model)]
#[derive(Debug, Clone)]
pub struct DownloadTicket {
    pub download_url: String,
    pub etag: String,
    pub version_id: Uuid,
}

/// Quota metric name used for storage preflight checks.
pub(super) const QUOTA_METRIC_NAME: &str =
    gts_id!("cf.qe.metric.type.v1~cf.qe.metric.file_storage_bytes.v1");

/// The control-plane file service.
#[allow(unknown_lints, de0309_must_have_domain_model)]
pub struct FileService {
    pub(super) blob_cleaner: BlobCleaner,
    pub(super) store: Store,
    pub(super) backends: BackendRegistry,
    pub(super) issuer: Arc<Issuer>,
    pub(super) authorizer: Arc<dyn Authorizer>,
    pub(super) cfg: ServiceConfig,
    /// `None` disables quota checks; when present, client errors deny the request (fail-closed).
    pub(super) quota_client: Option<Arc<dyn QuotaClient>>,
    /// `None` disables usage reporting; failures are logged and swallowed.
    pub(super) usage_reporter: Option<Arc<dyn UsageReporter>>,
    /// Defaults to a no-op; `with_metrics` installs the real meter.
    pub(super) metrics: Arc<dyn FileStorageMetricsPort>,
}

impl FileService {
    pub fn new(
        store: Store,
        backends: BackendRegistry,
        issuer: Arc<Issuer>,
        authorizer: Arc<dyn Authorizer>,
        cfg: ServiceConfig,
        quota_client: Option<Arc<dyn QuotaClient>>,
        usage_reporter: Option<Arc<dyn UsageReporter>>,
    ) -> Self {
        Self {
            blob_cleaner: BlobCleaner::new(Arc::new(store.clone()), backends.clone()),
            store,
            backends,
            issuer,
            authorizer,
            cfg,
            quota_client,
            usage_reporter,
            metrics: Arc::new(NoopMetrics),
        }
    }

    /// Install a real metrics port (a builder step so `new()` keeps its signature).
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<dyn FileStorageMetricsPort>) -> Self {
        self.blob_cleaner = self.blob_cleaner.with_metrics(Arc::clone(&metrics));
        self.metrics = metrics;
        self
    }

    /// The cleaner of deleted versions' blobs, for the gear's background retry.
    #[must_use]
    pub fn blob_cleaner(&self) -> &BlobCleaner {
        &self.blob_cleaner
    }

    pub(super) fn tenant_scope(ctx: &SecurityContext) -> AccessScope {
        AccessScope::for_tenant(ctx.subject_tenant_id())
    }

    pub(super) fn backend_path(file_id: Uuid, version_id: Uuid) -> String {
        crate::domain::storage_layout::backend_path(file_id, version_id)
    }

    pub(super) fn validate_gts_type(t: &str) -> Result<(), DomainError> {
        if gts::GtsTypeId::try_new(t).is_ok() {
            Ok(())
        } else {
            Err(DomainError::invalid_gts_type(t))
        }
    }

    /// Token verifier backed by the control plane's signing key (used by the finalize
    /// handler to validate the sidecar's upload token).
    #[must_use]
    pub fn verifier(&self) -> crate::infra::signed_url::Verifier {
        self.issuer.verifier()
    }

    /// Mint a signed URL for `op` against `v`.
    ///
    /// `download_meta` is `Some((content_type, etag))` for `Op::Get` only, so the sidecar can
    /// emit `Content-Type`/`ETag` without a DB lookup; it is ignored for other ops.
    pub(super) fn sign_url(
        &self,
        op: Op,
        v: &VersionRef,
        constraints: UploadConstraints,
        download_meta: Option<(String, String)>,
    ) -> Result<String, DomainError> {
        self.sign_url_with_bind(op, v, constraints, download_meta, false)
    }

    /// `sign_url` with an explicit `bind_on_finalize` claim (only `create_file` with auto-bind).
    pub(super) fn sign_url_with_bind(
        &self,
        op: Op,
        v: &VersionRef,
        constraints: UploadConstraints,
        download_meta: Option<(String, String)>,
        bind_on_finalize: bool,
    ) -> Result<String, DomainError> {
        let verb = content_verb(op)?;
        let now = OffsetDateTime::now_utc();
        let (content_type, etag) = match op {
            Op::Get => download_meta.unwrap_or_default(),
            Op::Put | Op::MultipartPart => (String::new(), String::new()),
        };
        // Fresh correlation id per URL; the sidecar echoes it as `x-request-id` on finalize.
        let claims = Claims {
            op,
            file_id: v.file_id,
            version_id: v.version_id,
            backend_id: v.backend_id.clone(),
            backend_path: v.backend_path.clone(),
            exp: now.unix_timestamp() + self.cfg.default_url_ttl_secs,
            upload: constraints,
            multipart: MultipartClaims::default(),
            request_id: Uuid::now_v7().to_string(),
            content_type,
            etag,
            bind_on_finalize,
        };
        let token = self.issuer.issue(claims, now)?;
        Ok(format!(
            "{}/api/file-storage-data/v1/{}/{}/{}?fs-token={}",
            self.cfg.sidecar_base_url.trim_end_matches('/'),
            verb,
            v.file_id,
            v.version_id,
            token
        ))
    }

    /// Stable actor kind string for the audit log.
    pub(super) fn actor_kind(ctx: &SecurityContext) -> &'static str {
        match ctx.subject_type() {
            Some("app") => "app",
            _ => "user",
        }
    }

    /// Build a success audit entry for a file-scoped write operation.
    pub(super) fn audit_ok(
        ctx: &SecurityContext,
        file_id: Option<Uuid>,
        operation: AuditOperation,
        detail: serde_json::Value,
    ) -> AuditEntry {
        AuditEntry::success(
            ctx.subject_tenant_id(),
            Self::actor_kind(ctx),
            ctx.subject_id(),
            file_id,
            operation,
            detail,
        )
    }

    /// Fire-and-forget usage delta; a failing reporter must not block file operations.
    pub(super) fn report_usage(&self, delta: UsageDelta) {
        if let Some(reporter) = self.usage_reporter.clone() {
            tokio::spawn(async move {
                reporter.report(delta).await;
            });
        }
    }

    pub(super) fn make_file_event(
        tenant_id: Uuid,
        owner_id: Uuid,
        file_id: Uuid,
        event_type: &str,
        payload: serde_json::Value,
    ) -> FileEvent {
        FileEvent {
            tenant_id,
            owner_id,
            file_id,
            event_type: event_type.to_owned(),
            payload,
        }
    }
}

/// Delete a blob that no version row references (a losing or superseded copy, an object assembled
/// for a reclaimed session), logging (not failing) on error. Nothing retries it: a failure leaves
/// the blob behind. Blobs of deleted versions go through [`crate::domain::blob_cleanup`] instead.
/// Shared by `FileService` and `MultipartService`.
pub(crate) async fn best_effort_blob_delete(
    backends: &BackendRegistry,
    metrics: &dyn FileStorageMetricsPort,
    backend_id: &str,
    path: &str,
) {
    let Ok(backend) = backends.get(backend_id) else {
        tracing::warn!(backend_id, path, "best-effort delete: unknown backend");
        return;
    };
    if let Err(err) = backend.delete(path).await {
        metrics.record_backend_error(backend_id, "delete");
        tracing::warn!(?err, path, "best-effort backend delete failed");
    }
}

/// Map an `Op` to its sidecar path segment.
///
/// `Op::MultipartPart` is rejected: part uploads use a distinct route with part-specific
/// claims, and `MultipartService::initiate` is the single place that mints those URLs.
fn content_verb(op: Op) -> Result<&'static str, DomainError> {
    match op {
        Op::Get => Ok("download"),
        Op::Put => Ok("upload"),
        Op::MultipartPart => Err(DomainError::InternalError),
    }
}

/// A minimal reference to a version's backend location, for URL signing.
#[allow(unknown_lints, de0309_must_have_domain_model)]
pub(super) struct VersionRef {
    pub(super) file_id: Uuid,
    pub(super) version_id: Uuid,
    pub(super) backend_id: String,
    pub(super) backend_path: String,
}

/// Serializable `UploadTicket` stored in the idempotency record.
#[allow(unknown_lints, de0309_must_have_domain_model)]
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct IdempotencyTicket {
    pub(super) file_id: Uuid,
    pub(super) version_id: Uuid,
    pub(super) upload_url: String,
    /// The `bind` mode minted into the token at the original `create_file`; a replay re-mints with it.
    /// `None`: the ticket was written by a binary from before `bind` existed, so the original create
    /// was manual; a replay skips the mode comparison and re-signs with `bind_on_finalize = false`.
    #[serde(default)]
    pub(super) auto_bind: Option<bool>,
}

impl From<IdempotencyTicket> for UploadTicket {
    fn from(t: IdempotencyTicket) -> Self {
        Self {
            file_id: t.file_id,
            version_id: t.version_id,
            upload_url: t.upload_url,
        }
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod service_tests;
