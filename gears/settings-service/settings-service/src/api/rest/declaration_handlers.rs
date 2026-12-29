//! Declaration read handlers.
//!
//! Each obtains its `AccessScope` from the enforcement point before it touches
//! the service, so authorization is not something a handler can forget: the
//! scope is the argument every read needs, and there is no way to get one except
//! by asking the policy decision point.

use std::sync::Arc;
use toolkit_db::legacy::DbExt;

use axum::extract::Path;
use axum::response::Response;
use axum::{Extension, Json};
use toolkit::api::canonical_prelude::*;
use toolkit::api::odata::OData;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::api::authz::{Permission, PermissionEnforcer};
use crate::api::rest::declaration_dto::DeclarationDto;
use crate::api::rest::page_dto::PageDto;
use crate::domain::declaration::{
    Created, DeclarationRepository, DeclarationService, RenderedDeclaration,
};
use crate::domain::error::DomainError;
use crate::domain::ports::SecurityMetrics;
use crate::domain::validation::TypeReader;

/// The concrete service the routes carry.
pub type ConcreteDeclarationService =
    DeclarationService<crate::infra::storage::declaration_repo::DeclarationRepo>;

/// `GET /settings-service/v1/declarations/{id}`
///
/// # Errors
/// `403` when the caller is not entitled to read declarations, `404` when no
/// such declaration exists **or** it falls outside the caller's administrative
/// domain.
pub async fn get_declaration<R: DeclarationRepository>(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<DeclarationService<R>>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-2
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-3
    let scope = enforcer
        .access_scope(
            security.as_ref(),
            &ctx,
            Permission::DeclarationRead,
            Some(id),
        )
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-3
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-2

    let conn = db.conn().map_err(|err| DomainError::Internal {
        diagnostic: err.to_string(),
    })?;

    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-7
    // The service applies the visibility rule and answers not-found for a
    // declaration outside the caller's domain, so this handler cannot leak an
    // existence signal by handling the two cases differently -- it receives one
    // error for both.
    let declaration = svc.get(TypeReader::Caller(&ctx), &conn, &scope, id).await?;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-7

    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-9
    let dto = DeclarationDto::from(declaration);
    let etag = dto.etag.clone();
    Ok((
        [(axum::http::header::ETAG, super::etag_header(&etag))],
        Json(dto),
    ))
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-9
}

/// `GET /settings-service/v1/declarations`
///
/// # Errors
/// `403` when the caller is not entitled, `400` when the query names an
/// unmapped field, uses an unsupported option, or carries an undecodable
/// cursor.
pub async fn list_declarations<R: DeclarationRepository>(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<DeclarationService<R>>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    OData(query): OData,
) -> ApiResult<impl IntoResponse> {
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-2
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-3
    let scope = enforcer
        .access_scope(security.as_ref(), &ctx, Permission::DeclarationRead, None)
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-3
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-2

    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-5
    // The `OData` extractor binds `$filter`, `$orderby`, the page size and the
    // cursor off the URL and rejects a malformed expression or an undecodable
    // cursor before this body runs. The unmapped-field rejection happens a layer
    // deeper, when the parsed tree is resolved against the declared
    // `DeclarationFilterField` surface.
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-5

    let conn = db.conn().map_err(|err| DomainError::Internal {
        diagnostic: err.to_string(),
    })?;

    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-9
    let page = svc
        .list(TypeReader::Caller(&ctx), &conn, &scope, &query)
        .await?;
    Ok(Json(PageDto::counted(page, DeclarationDto::from)))
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-9
}

/// The concrete administrative service the mutation routes carry.
pub type ConcreteDeclarationAdmin = crate::domain::declaration::DeclarationAdmin<
    crate::infra::storage::declaration_repo::DeclarationRepo,
    crate::infra::storage::category_repo::CategoryRepo,
    crate::infra::storage::value_repo::ValueRepo,
    crate::infra::storage::audit_store::AuditStore,
    crate::infra::storage::pending_secret_repo::PendingSecretRepo,
    crate::infra::storage::activation_repo::ActivationRepo,
>;

/// `POST /settings-service/v1/declarations`
///
/// # Errors
/// `403` when the caller is not entitled or a revive lacks step-up, `404` when
/// the category does not exist, `400` on a key segment, classification,
/// default or scope class the rules refuse, `409` on an active declaration at
/// the key, a leaf name held in the category, or a revive that changes what a
/// revive may not, `401` with a challenge when step-up is required.
#[allow(
    clippy::too_many_arguments,
    reason = "one extractor per extension the handler reads"
)]
pub async fn create_declaration(
    Extension(ctx): Extension<SecurityContext>,
    Extension(admin): Extension<Arc<ConcreteDeclarationAdmin>>,
    Extension(svc): Extension<Arc<ConcreteDeclarationService>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<crate::api::rest::declaration_dto::CreateDeclarationRequest>,
) -> ApiResult<Response> {
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-create:p1:inst-decl-create-1
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-create:p1:inst-decl-create-2
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-create:p1:inst-decl-create-3
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-reactivate:p1:inst-decl-react-1
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-reactivate:p1:inst-decl-react-2
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-reactivate:p1:inst-decl-react-3
    let scope = enforcer
        .access_scope(security.as_ref(), &ctx, Permission::DeclarationCreate, None)
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-reactivate:p1:inst-decl-react-3
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-reactivate:p1:inst-decl-react-2
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-reactivate:p1:inst-decl-react-1
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-create:p1:inst-decl-create-3
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-create:p1:inst-decl-create-2
    let actor = crate::api::rest::value_handlers::actor(
        &ctx,
        &headers,
        crate::domain::category::domain_visibility(&scope),
    );
    let request = crate::domain::declaration::CreateDeclaration::try_from(body)?;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-create:p1:inst-decl-create-1
    let request_id = actor.request_id.clone();
    let actor_subject = actor.subject();
    let admin_for_tx = Arc::clone(&admin);
    // The answer is rendered before the commit: it reads the value type's
    // traits, and a registry that refuses or cannot answer must roll the
    // change back, not report a failure of a change that stands.
    let outcome = db
        .db()
        .transaction_ref_mapped::<_, (Created, RenderedDeclaration), DomainError>(move |tx| {
            Box::pin(async move {
                let created = admin_for_tx.create(tx, &scope, request, &actor).await?;
                let rendered = svc
                    .render_one(actor.reader(), created.declaration.clone())
                    .await?;
                Ok((created, rendered))
            })
        })
        .await;
    let (created, rendered) = match outcome {
        Ok(created) => created,
        Err(err @ DomainError::StepUpRequired { .. }) => {
            return Ok(crate::api::rest::value_handlers::step_up_challenge(err));
        }
        Err(err) => return Err(err.into()),
    };
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-evolve:p1:inst-decl-evolve-7
    // Retained values re-enter resolution on a revive; on an evolution the old
    // key leaves it and the new one enters. Nothing cached may keep answering
    // for either; then the request's end, one broadcast naming what changed.
    admin
        .after_create(&created, &request_id, &actor_subject)
        .await;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-evolve:p1:inst-decl-evolve-7
    let location = format!(
        "/settings-service/v1/declarations/{}",
        created.declaration.id
    );
    let dto = crate::api::rest::declaration_dto::CreatedDeclarationDto {
        declaration: DeclarationDto::from(rendered),
        reactivated: created.reactivated,
        evolved: created.evolved,
    };
    let etag = dto.declaration.etag.clone();
    // A revive or an evolution answers `200`: the setting was already there,
    // and the body says which with `reactivated` or `evolved`. Only a
    // genuinely new setting is a `201`.
    let status = if created.reactivated || created.evolved {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((
        status,
        [
            (axum::http::header::ETAG, super::etag_header(&etag)),
            (axum::http::header::LOCATION, location),
        ],
        Json(dto),
    )
        .into_response())
}

/// `PATCH /settings-service/v1/declarations/{id}`
///
/// # Errors
/// `403` when the caller is not entitled, `404` when no such declaration
/// exists or it is outside the caller's domain, `409` on a contributed
/// declaration, `428`/`412` on `If-Match`, `400` on an immutable or unknown
/// field, `401` with a challenge when a field needs step-up.
// Axum extractors, one per dependency; bundling them would hide what the
// handler needs.
#[allow(clippy::too_many_arguments)]
pub async fn update_declaration(
    Extension(ctx): Extension<SecurityContext>,
    Extension(admin): Extension<Arc<ConcreteDeclarationAdmin>>,
    Extension(svc): Extension<Arc<ConcreteDeclarationService>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
    Json(body): Json<serde_json::Map<String, serde_json::Value>>,
) -> ApiResult<Response> {
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-update:p1:inst-decl-update-1
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-update:p1:inst-decl-update-2
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-update:p1:inst-decl-update-3
    let scope = enforcer
        .access_scope(
            security.as_ref(),
            &ctx,
            Permission::DeclarationUpdate,
            Some(id),
        )
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-update:p1:inst-decl-update-3
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-update:p1:inst-decl-update-2
    let actor = crate::api::rest::value_handlers::actor(
        &ctx,
        &headers,
        crate::domain::category::domain_visibility(&scope),
    );
    let if_match = crate::api::rest::if_match(&headers).map(str::to_owned);
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-update:p1:inst-decl-update-1
    let request_id = actor.request_id.clone();
    let admin_for_tx = Arc::clone(&admin);
    // The answer is rendered before the commit: it reads the value type's
    // traits, and a registry that refuses or cannot answer must roll the
    // change back, not report a failure of a change that stands.
    let outcome = db
        .db()
        .transaction_ref_mapped::<_, (RenderedDeclaration, bool), DomainError>(move |tx| {
            Box::pin(async move {
                let (updated, reclassified) = admin_for_tx
                    .update_change(tx, &scope, id, if_match.as_deref(), &body, &actor)
                    .await?;
                let rendered = svc.render_one(actor.reader(), updated).await?;
                Ok((rendered, reclassified))
            })
        })
        .await;
    let (updated, reclassified) = match outcome {
        Ok(updated) => updated,
        Err(err @ DomainError::StepUpRequired { .. }) => {
            return Ok(crate::api::rest::value_handlers::step_up_challenge(err));
        }
        Err(err) => return Err(err.into()),
    };
    // Evicted again now the change is durable: a reader between the
    // in-transaction eviction and the commit could have re-populated the entry
    // under the old classification.
    admin
        .after_update(&updated.declaration.key, reclassified, &request_id)
        .await;
    let dto = DeclarationDto::from(updated);
    let etag = dto.etag.clone();
    Ok((
        [(axum::http::header::ETAG, super::etag_header(&etag))],
        Json(dto),
    )
        .into_response())
}

/// `DELETE /settings-service/v1/declarations/{id}`
///
/// # Errors
/// As [`update_declaration`], and `401` with a challenge whenever step-up is
/// missing: retire always requires it.
// Axum extractors, one per dependency; bundling them would hide what the
// handler needs.
#[allow(clippy::too_many_arguments)]
pub async fn retire_declaration(
    Extension(ctx): Extension<SecurityContext>,
    Extension(admin): Extension<Arc<ConcreteDeclarationAdmin>>,
    Extension(svc): Extension<Arc<ConcreteDeclarationService>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Response> {
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-retire:p1:inst-decl-retire-1
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-retire:p1:inst-decl-retire-2
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-retire:p1:inst-decl-retire-3
    let scope = enforcer
        .access_scope(
            security.as_ref(),
            &ctx,
            Permission::DeclarationDelete,
            Some(id),
        )
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-retire:p1:inst-decl-retire-3
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-retire:p1:inst-decl-retire-2
    let actor = crate::api::rest::value_handlers::actor(
        &ctx,
        &headers,
        crate::domain::category::domain_visibility(&scope),
    );
    let if_match = crate::api::rest::if_match(&headers).map(str::to_owned);
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-retire:p1:inst-decl-retire-1
    let request_id = actor.request_id.clone();
    let actor_subject = actor.subject();
    let admin_for_tx = Arc::clone(&admin);
    // The answer is rendered before the commit: it reads the value type's
    // traits, and a registry that refuses or cannot answer must roll the
    // change back, not report a failure of a change that stands.
    let outcome = db
        .db()
        .transaction_ref_mapped::<_, (RenderedDeclaration, bool), DomainError>(move |tx| {
            Box::pin(async move {
                let (retired, changed) = admin_for_tx
                    .retire_change(tx, &scope, id, if_match.as_deref(), &actor)
                    .await?;
                let rendered = svc.render_one(actor.reader(), retired).await?;
                Ok((rendered, changed))
            })
        })
        .await;
    let (retired, changed) = match outcome {
        Ok(retired) => retired,
        Err(err @ DomainError::StepUpRequired { .. }) => {
            return Ok(crate::api::rest::value_handlers::step_up_challenge(err));
        }
        Err(err) => return Err(err.into()),
    };
    // Evicted again now the status is durable: a reader between the in-transaction
    // eviction and the commit could have re-populated the entry.
    admin
        .after_retire(
            &retired.declaration.key,
            changed,
            &request_id,
            &actor_subject,
        )
        .await;
    let dto = DeclarationDto::from(retired);
    let etag = dto.etag.clone();
    Ok((
        [(axum::http::header::ETAG, super::etag_header(&etag))],
        Json(dto),
    )
        .into_response())
}

/// `POST /settings-service/v1/declarations/{id}/purge`
///
/// Purge a retired declaration. The gates come first — `delete`
/// authorization, then step-up inside the service — before any row is read.
/// Once the transaction commits, the Credential Store entries it held are
/// released and the answer waits for that to end.
///
/// # Errors
/// `403` without `delete` authorization, `401` with a challenge without a
/// fresh step-up, `404` when the declaration is absent or outside the caller's
/// domain, `409` for a contributed declaration or one that is not retired,
/// `428` / `412` on the tag.
// Axum extractors, one per dependency; bundling them would hide what the
// handler needs.
pub async fn purge_declaration(
    Extension(ctx): Extension<SecurityContext>,
    Extension(admin): Extension<Arc<ConcreteDeclarationAdmin>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Response> {
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-1
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-2
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-3
    let scope = enforcer
        .access_scope(
            security.as_ref(),
            &ctx,
            Permission::DeclarationDelete,
            Some(id),
        )
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-3
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-2
    let actor = crate::api::rest::value_handlers::actor(
        &ctx,
        &headers,
        crate::domain::category::domain_visibility(&scope),
    );
    let if_match = crate::api::rest::if_match(&headers).map(str::to_owned);
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-1
    let request_id = actor.request_id.clone();
    // The whole hand-off — transaction, eviction, release — is one detached
    // task, and the handler only awaits its handle: a client that disconnects
    // while the commit is in flight drops the handler, never the task, so the
    // references collected under the lock are not lost with it.
    let task = tokio::spawn(async move {
        let admin_for_tx = Arc::clone(&admin);
        // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-16
        let outcome = db
            .db()
            .transaction_ref_mapped::<_, crate::domain::declaration::PurgedDeclaration, DomainError>(
                move |tx| {
                    Box::pin(async move {
                        admin_for_tx
                            .purge(tx, &scope, id, if_match.as_deref(), &actor)
                            .await
                    })
                },
            )
            .await;
        // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-16
        let mut purged = match outcome {
            Ok(purged) => purged,
            // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-6
            Err(err @ DomainError::StepUpRequired { .. }) => {
                return Ok(crate::api::rest::value_handlers::step_up_challenge(err));
            }
            // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-6
            Err(err) => return Err(err),
        };
        // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-17
        // Evicted again now the delete is durable: a reader between the
        // in-transaction eviction and the commit could have re-populated the
        // entry.
        admin.evict(&purged.key);
        // The references kept for another declaration are checked again on a
        // fresh connection: a purge of that one, committed meanwhile, leaves
        // nobody else to release them. A check that cannot run keeps them.
        match db.conn() {
            Ok(conn) => admin.reclaim_kept(&conn, &mut purged).await,
            Err(err) => tracing::warn!(
                key = %purged.key,
                kept = purged.kept_secrets.len(),
                err = %err,
                "declaration purge: no connection to check the kept references again; they stay kept"
            ),
        }
        // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-17
        // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-23
        // The purge stands whatever the release does, so its summary is not an
        // answer; the wait is what keeps the `204` behind the end of the
        // release.
        admin.release_purged(purged, &request_id).await;
        Ok(StatusCode::NO_CONTENT.into_response())
        // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-purge:p2:inst-decl-purge-23
    });
    match task.await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(err)) => Err(err.into()),
        Err(join) => Err(DomainError::Internal {
            diagnostic: format!("the purge task did not finish: {join}"),
        }
        .into()),
    }
}
