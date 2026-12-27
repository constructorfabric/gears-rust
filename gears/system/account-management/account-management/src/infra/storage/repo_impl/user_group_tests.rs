#![allow(clippy::expect_used)]

use sea_orm::DbErr;
use toolkit_db::secure::ScopeError;

use super::map_group_write_err;
use crate::domain::error::DomainError;
use crate::infra::storage::repo_impl::helpers::TxError;

fn map(message: &str) -> TxError {
    map_group_write_err(ScopeError::Db(DbErr::Custom(message.to_owned())))
}

#[test]
fn a_violation_of_the_name_index_means_the_name_is_taken() {
    for message in [
        "duplicate key value violates unique constraint \"ux_user_groups_name_key\"",
        "UNIQUE constraint failed: user_groups.tenant_id, user_groups.name_key",
    ] {
        let TxError::Domain(DomainError::UserGroupConflict { reason, .. }) = map(message) else {
            panic!("{message} must be a user-group conflict");
        };
        assert_eq!(reason.as_wire(), "GROUP_NAME_TAKEN");
    }
}

#[test]
fn any_other_violation_keeps_its_database_error() {
    for message in [
        "duplicate key value violates unique constraint \"ux_user_groups_id\"",
        "UNIQUE constraint failed: user_groups.id",
        "null value in column \"name_key\" violates not-null constraint",
    ] {
        assert!(matches!(map(message), TxError::Db(_)), "{message}");
    }
}
