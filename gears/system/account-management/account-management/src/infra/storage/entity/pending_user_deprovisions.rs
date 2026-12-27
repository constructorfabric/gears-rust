//! `pending_user_deprovisions` `SeaORM` entity — the record of a user deletion
//! (see [`crate::domain::user::pending_deprovision`] for the lifecycle).
//!
//! Schema (per dialect):
//!
//! * `tenant_id`    `UUID` / `TEXT`        PRIMARY KEY (with `user_id`).
//! * `user_id`      `UUID` / `TEXT`        PRIMARY KEY (with `tenant_id`).
//! * `created_at`   `TIMESTAMPTZ` / `TEXT` NOT NULL DEFAULT now.
//! * `state`        `SMALLINT`             NOT NULL DEFAULT 0.
//! * `attempt_id`   `UUID` / `TEXT`        NULL.
//! * `actor_id`, `actor_type`, `actor_tenant_id` and `correlation_id`: who made the
//!   last attempt, and in which request. NULL for a row of an earlier release.
//! * `updated_at`   `TIMESTAMPTZ` / `TEXT` NOT NULL DEFAULT now.
//! * `confirmed_at` `TIMESTAMPTZ` / `TEXT` NULL, set in every state but 0.
//!
//! A replica of a release before `m0013` writes only the first two columns and
//! removes the row when the deletion is over. Such a row is a pending deletion.
//!
//! `Scopable(no_tenant, ...)`: the row is AM's own bookkeeping for an
//! operation the caller was already authorized for, written only by
//! `UserService::delete_user` and by the sweep of AM itself. An addition to a
//! user group reads it too. It is never surfaced through the SDK.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "pending_user_deprovisions")]
#[secure(no_tenant, no_resource, no_owner, no_type)]
pub struct Model {
    /// Tenant named in the DELETE request; the user was confirmed to
    /// belong to it before the row was written.
    #[sea_orm(primary_key, auto_increment = false)]
    pub tenant_id: Uuid,
    /// The user being deleted.
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: Uuid,
    /// When the first attempt began.
    pub created_at: OffsetDateTime,
    /// See [`crate::domain::user::pending_deprovision::DeletionPhase`].
    pub state: i16,
    /// The last attempt to delete the user.
    pub attempt_id: Option<Uuid>,
    /// The subject that has made it, for the audit. Its home tenant is there too, or
    /// neither of them.
    pub actor_id: Option<Uuid>,
    pub actor_type: Option<String>,
    pub actor_tenant_id: Option<Uuid>,
    /// The `x-request-id` of its request.
    pub correlation_id: Option<String>,
    /// The last progress, or the last time that the sweep failed.
    pub updated_at: OffsetDateTime,
    /// When it was first known that the user is gone.
    pub confirmed_at: Option<OffsetDateTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
