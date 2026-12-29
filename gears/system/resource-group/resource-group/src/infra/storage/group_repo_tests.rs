// Created: 2026-08-28 by Constructor Tech
//! Unit tests for `map_insert_error` and `HierarchyFilter`.
//!
//! `ScopeError::is_unique_violation`/`is_foreign_key_violation` classify
//! through a typed `sql_err()` fast path that needs a real driver-produced
//! `DbErr` (its constructors are crate-private -- see the test module on
//! `toolkit_db::secure::error`), so these build the `DbErr::Custom` fallback
//! shape instead: the same message-matching path a caller sees when an error
//! has been re-wrapped through `to_string()` before it gets here. What is
//! under test is the *mapping* from a classified violation to a
//! `DomainError`, not the classification itself -- that lives in
//! `toolkit_db::secure::error` and is exercised there.
use sea_orm::DbErr;

use super::{FK_RESOURCE_GROUP_PARENT, HierarchyFilter, map_insert_error};
use crate::domain::error::DomainError;
use toolkit_db::secure::ScopeError;

fn fk_violation(constraint: &str) -> ScopeError {
    ScopeError::Db(DbErr::Custom(format!(
        "error returned from database: insert or update on table \"resource_group\" violates \
         foreign key constraint \"{constraint}\" on table \"resource_group\""
    )))
}

fn unique_violation() -> ScopeError {
    ScopeError::Db(DbErr::Custom(
        "error returned from database: duplicate key value violates unique constraint \
         \"resource_group_pkey\""
            .to_owned(),
    ))
}

#[test]
fn fk_resource_group_parent_maps_to_group_not_found_by_parent_id() {
    let id = uuid::Uuid::now_v7();
    let parent_id = uuid::Uuid::now_v7();
    assert_ne!(id, parent_id, "the two ids must be distinguishable below");

    let err = map_insert_error(&fk_violation(FK_RESOURCE_GROUP_PARENT), id, Some(parent_id));

    match err {
        DomainError::GroupNotFound { id: reported_id } => {
            assert_eq!(
                reported_id, parent_id,
                "must name the parent that is missing, not the group being inserted"
            );
        }
        other => panic!("expected GroupNotFound, got: {other}"),
    }
}

#[test]
fn another_foreign_key_is_not_reported_as_group_not_found() {
    // Only the parent constraint means "the parent is gone"; any other
    // foreign key must not be answered with `GroupNotFound`.
    let id = uuid::Uuid::now_v7();
    let parent_id = uuid::Uuid::now_v7();

    let err = map_insert_error(
        &fk_violation("fk_some_other_constraint"),
        id,
        Some(parent_id),
    );

    assert!(
        !matches!(err, DomainError::GroupNotFound { .. }),
        "another foreign key must not be mistaken for a missing parent, got: {err}"
    );
    assert!(
        matches!(err, DomainError::Database(_)),
        "expected a database error, got: {err}"
    );
}

#[test]
fn fk_resource_group_parent_without_a_parent_id_stays_a_database_error() {
    // A root group has no `parent_id` to name. `fk_resource_group_parent`
    // firing anyway would be a contradiction in terms, not a case this
    // mapping should have an opinion about -- it falls back to a plain
    // database error rather than guessing.
    let id = uuid::Uuid::now_v7();

    let err = map_insert_error(&fk_violation(FK_RESOURCE_GROUP_PARENT), id, None);

    assert!(
        matches!(err, DomainError::Database(_)),
        "expected a database error, got: {err}"
    );
}

#[test]
fn unique_violation_maps_to_group_already_exists_by_inserted_id() {
    let id = uuid::Uuid::now_v7();
    let parent_id = uuid::Uuid::now_v7();

    let err = map_insert_error(&unique_violation(), id, Some(parent_id));

    match err {
        DomainError::GroupAlreadyExists { id: reported_id } => {
            assert_eq!(
                reported_id, id,
                "must name the group being inserted, not its parent"
            );
        }
        other => panic!("expected GroupAlreadyExists, got: {other}"),
    }
}

fn hierarchy_filter(raw: &str) -> Result<HierarchyFilter, DomainError> {
    let filter = toolkit_odata::parse_filter_string(raw).expect("valid syntax");
    HierarchyFilter::parse(&toolkit_odata::ODataQuery::new().with_filter(filter.into_expr()))
}

/// The REST extractor accepts 2000 nodes, which is 500 comparisons. An overflow of the
/// stack aborts the test process.
#[test]
fn the_longest_hierarchy_filter_keeps_every_predicate_and_needs_little_stack() {
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            let mut terms = vec!["type ne 'a'"; 498];
            terms.push("hierarchy/depth ge 1");
            terms.push("hierarchy/depth le 3");
            let filter = hierarchy_filter(&terms.join(" and ")).expect("a conjunction");
            assert_eq!((filter.types.len(), filter.depths.len()), (498, 2));
            assert!(filter.matches_depth(2) && !filter.matches_depth(4));
        })
        .expect("thread")
        .join()
        .expect("no panic");
}

#[test]
fn a_hierarchy_filter_is_only_a_conjunction() {
    let grouped = "type eq 'a' and (hierarchy/depth ge 1 and hierarchy/depth le 3)";
    let filter = hierarchy_filter(grouped).expect("a conjunction");
    assert_eq!((filter.types.len(), filter.depths.len()), (1, 2));

    for refused in [
        "type eq 'a' or type eq 'b'",
        "type eq 'a' and (type eq 'b' or hierarchy/depth ge 1)",
        "not (type eq 'a') and hierarchy/depth ge 1",
    ] {
        let error = hierarchy_filter(refused).expect_err(refused);
        assert!(matches!(error, DomainError::Validation { .. }), "{error}");
    }
}
