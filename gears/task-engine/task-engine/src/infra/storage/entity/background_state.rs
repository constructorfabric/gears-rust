//! `te_background_state`: what the background work remembers.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;

/// One fact of the background work, with the moment it was last true: the
/// end of the last daily cleanup, or the last sign of life of an instance.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "te_background_state")]
#[secure(unrestricted)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub name: String,
    pub at: OffsetDateTime,
    /// What the fact says besides its moment, if anything.
    pub value: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
