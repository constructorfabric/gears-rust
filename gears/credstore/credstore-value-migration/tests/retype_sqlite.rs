// Created: 2026-11-10 by Constructor Tech
//! The type ids of the rows over `SQLite`: the v1 ids become the v2 ids in the
//! activating phase, with the built-in table and the operator's `--type-map`. No Docker.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::use_debug,
    reason = "tests"
)]

mod common;

use std::path::Path;

use common::{Fixture, Row, expect_exit, tenant, type_a, type_a_v2, type_b, type_b_v2};
use credstore_value_migration::Exit;
use credstore_value_migration::types::{builtin_pairs, parse_type_map};
use toolkit_gts::gts_id;
use uuid::Uuid;

const CUSTOM_OLD: &str = gts_id!("cf.core.credstore.secret.v1~example.app.creds.custom.v1~");
const CUSTOM_NEW: &str = gts_id!("cf.core.credstore.credential.v1~example.app.creds.custom.v1~");
const OTHER_NEW: &str = gts_id!("cf.core.credstore.credential.v1~example.app.creds.other.v1~");

fn custom() -> (Uuid, Uuid) {
    let pair =
        credstore_value_migration::types::TypePair::from_ids(CUSTOM_OLD, CUSTOM_NEW).unwrap();
    (pair.old, pair.new)
}

fn write_map(dir: &Path, text: &str) -> String {
    let path = dir.join(format!("types-{}.map", text.len()));
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

fn typed(row: Row, ty: Uuid) -> Row {
    Row { ty, ..row }
}

async fn type_of(f: &Fixture, row: &Row) -> Uuid {
    f.secret_type(row.id).await.unwrap()
}

#[tokio::test]
async fn every_built_in_type_is_remapped_and_the_values_still_resolve() {
    let f = Fixture::sqlite().await;
    let pairs = builtin_pairs();
    let mut rows = Vec::new();
    for (n, pair) in pairs.iter().enumerate() {
        let n = n as u128;
        let row = typed(
            Row::valued(100 + n, tenant(1), &format!("ref-{n}")),
            pair.old,
        );
        f.seed(&row, &row.value()).await;
        rows.push(row);
    }

    let run = f.run(&["migrate"]).await;
    expect_exit(&run, Exit::Success);

    for (row, pair) in rows.iter().zip(&pairs) {
        assert_eq!(type_of(&f, row).await, pair.new, "{}", pair.new_id);
        let (status, version, fallback, _) = f.secret(row.id).await.unwrap();
        assert_eq!((status, fallback), (2, 1));
        assert!(version.is_some());
    }
    assert!(
        run.out.contains(
            "type ids: 10 built-in v1 type(s) to remap, 0 remapped by --type-map, 0 already v2, 0 unknown"
        ),
        "{}",
        run.out
    );
    assert!(
        run.out.contains(
            "10 remapped by the built-in table, 0 remapped by --type-map, 0 already v2, 0 left unmapped"
        ),
        "{}",
        run.out
    );
}

#[tokio::test]
async fn rows_without_a_value_are_remapped_too() {
    let f = Fixture::sqlite().await;
    let missing = typed(Row::valued(1, tenant(1), "gone"), type_b());
    f.insert(&missing).await;

    expect_exit(&f.run(&["migrate", "--accept-losses"]).await, Exit::Success);

    assert_eq!(type_of(&f, &missing).await, type_b_v2());
    let (status, version, fallback, _) = f.secret(missing.id).await.unwrap();
    assert_eq!((status, version, fallback), (4, None, 2));
}

#[tokio::test]
async fn a_row_that_already_has_a_v2_type_keeps_it() {
    let f = Fixture::sqlite().await;
    let row = typed(Row::valued(1, tenant(1), "new-already"), type_a_v2());
    f.seed(&row, &row.value()).await;

    let run = f.run(&["migrate"]).await;
    expect_exit(&run, Exit::Success);

    assert_eq!(type_of(&f, &row).await, type_a_v2());
    assert!(run.out.contains("1 already v2, 0 unknown"), "{}", run.out);
}

#[tokio::test]
async fn an_unknown_type_stops_the_run_and_lists_its_rows() {
    let f = Fixture::sqlite().await;
    let unknown = Uuid::from_u128(0xdead);
    let known = typed(Row::valued(1, tenant(1), "known"), type_a());
    let strange_a = typed(Row::valued(2, tenant(2), "strange-a"), unknown);
    let strange_b = typed(Row::valued(3, tenant(3), "strange-b"), unknown);
    // An unfinished row never survives m0002: its type does not matter.
    let unfinished = typed(
        Row::valued(4, tenant(4), "half").with_status(1),
        Uuid::from_u128(0xbeef),
    );
    for row in [&known, &strange_a, &strange_b, &unfinished] {
        f.seed(row, &row.value()).await;
    }

    let run = f.run(&["migrate"]).await;

    expect_exit(&run, Exit::Decision);
    assert!(
        run.out.contains(&format!("UNKNOWN TYPE {unknown}: 2")),
        "{}",
        run.out
    );
    for row in [&strange_a, &strange_b] {
        assert!(
            run.out.contains(&format!(
                "id={} tenant={} reference={}",
                row.id, row.tenant, row.reference
            )),
            "{}",
            run.out
        );
    }
    assert!(
        !run.out.contains(&format!("{}", Uuid::from_u128(0xbeef))),
        "{}",
        run.out
    );
    assert!(run.out.contains("--type-map") && run.out.contains("--accept-losses"));
    // Nothing was changed.
    assert_eq!(f.new.puts.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(f.phase().await, "verifying");
    assert_eq!(type_of(&f, &known).await, type_a());
}

#[tokio::test]
async fn accepting_the_losses_leaves_unknown_rows_on_their_old_type() {
    let f = Fixture::sqlite().await;
    let unknown = Uuid::from_u128(0xdead);
    let known = typed(Row::valued(1, tenant(1), "known"), type_a());
    let strange = typed(Row::valued(2, tenant(2), "strange"), unknown);
    for row in [&known, &strange] {
        f.seed(row, &row.value()).await;
    }
    expect_exit(&f.run(&["migrate"]).await, Exit::Decision);

    let run = f.run(&["migrate", "--accept-losses"]).await;

    expect_exit(&run, Exit::Success);
    assert_eq!(type_of(&f, &known).await, type_a_v2());
    assert_eq!(type_of(&f, &strange).await, unknown);
    assert!(
        run.out.contains("1 remapped by the built-in table, 0 remapped by --type-map, 0 already v2, 1 left unmapped"),
        "{}",
        run.out
    );
    // The value of the unmapped row was still moved.
    assert!(f.secret(strange.id).await.unwrap().1.is_some());
}

#[tokio::test]
async fn a_type_map_covers_the_operators_own_types() {
    let f = Fixture::sqlite().await;
    let dir = tempfile::tempdir().unwrap();
    let file = write_map(
        dir.path(),
        &format!("# custom types\n\n{CUSTOM_OLD} = {CUSTOM_NEW}\n"),
    );
    let (old, new) = custom();
    let own = typed(Row::valued(1, tenant(1), "own"), old);
    let builtin = typed(Row::valued(2, tenant(1), "builtin"), type_a());
    for row in [&own, &builtin] {
        f.seed(row, &row.value()).await;
    }

    let run = f.run(&["migrate", "--type-map", &file]).await;

    expect_exit(&run, Exit::Success);
    assert_eq!(type_of(&f, &own).await, new);
    assert_eq!(type_of(&f, &builtin).await, type_a_v2());
    assert!(
        run.out.contains("1 remapped by the built-in table, 1 remapped by --type-map, 0 already v2, 0 left unmapped"),
        "{}",
        run.out
    );
}

#[tokio::test]
async fn the_mapping_is_remembered_across_a_restart() {
    let f = Fixture::sqlite().await;
    let dir = tempfile::tempdir().unwrap();
    let file = write_map(dir.path(), &format!("{CUSTOM_OLD} = {CUSTOM_NEW}\n"));
    let (old, new) = custom();
    let own = typed(Row::valued(1, tenant(1), "own"), old);
    f.seed(&own, &own.value()).await;
    f.new.fail_put_from(Some(0));
    expect_exit(
        &f.run(&["migrate", "--type-map", &file]).await,
        Exit::Failure,
    );
    assert_eq!(f.phase().await, "copying");
    f.new.fail_put_from(None);

    // No --type-map this time: the recorded one is used.
    expect_exit(&f.run(&["migrate"]).await, Exit::Success);

    assert_eq!(type_of(&f, &own).await, new);
}

#[tokio::test]
async fn the_mapping_can_change_until_activating_and_not_after() {
    let f = Fixture::sqlite().await;
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = custom();
    let own = typed(Row::valued(1, tenant(1), "own"), old);
    f.seed(&own, &own.value()).await;

    // Unknown type, no map: the operator decides.
    expect_exit(&f.run(&["migrate"]).await, Exit::Decision);
    let file = write_map(dir.path(), &format!("{CUSTOM_OLD} = {CUSTOM_NEW}\n"));
    // Stops in tidying (past the point of no return for the mapping).
    f.new.fail_destroy_from(Some(0));
    expect_exit(
        &f.run(&["migrate", "--type-map", &file]).await,
        Exit::Failure,
    );
    assert_eq!(f.phase().await, "tidying");
    assert_eq!(type_of(&f, &own).await, new);
    f.new.fail_destroy_from(None);

    // Another mapping is refused, and changes nothing.
    let other = write_map(dir.path(), &format!("{CUSTOM_OLD} = {OTHER_NEW}\n"));
    let refused = f.run(&["migrate", "--type-map", &other]).await;
    expect_exit(&refused, Exit::Failure);
    assert!(
        refused.err.contains("--type-map differs"),
        "{}",
        refused.err
    );
    assert_eq!(f.phase().await, "tidying");

    // The same mapping, or none, resumes.
    expect_exit(
        &f.run(&["migrate", "--type-map", &file]).await,
        Exit::Success,
    );
    assert_eq!(type_of(&f, &own).await, new);
}

#[tokio::test]
async fn a_faulty_type_map_aborts_with_the_line_before_anything_is_touched() {
    let f = Fixture::sqlite().await;
    f.seed_standard().await;
    let dir = tempfile::tempdir().unwrap();
    let file = write_map(
        dir.path(),
        &format!("# one\n{CUSTOM_OLD} = {CUSTOM_NEW}\n{CUSTOM_OLD} = {CUSTOM_NEW}\n"),
    );

    let run = f.run(&["migrate", "--type-map", &file]).await;

    expect_exit(&run, Exit::Failure);
    assert!(
        run.err.contains("line 3") && run.err.contains("already mapped on line 2"),
        "{}",
        run.err
    );
    assert!(!f.table_exists("credstore_value_migration").await);
    assert_eq!(f.old.calls(), 0);

    let missing = f
        .run(&[
            "migrate",
            "--type-map",
            &dir.path().join("none").display().to_string(),
        ])
        .await;
    expect_exit(&missing, Exit::Failure);
    assert!(
        missing.err.contains("cannot read the file"),
        "{}",
        missing.err
    );
}

#[tokio::test]
async fn a_finished_migration_is_not_touched_by_another_run() {
    let f = Fixture::sqlite().await;
    let row = typed(Row::valued(1, tenant(1), "k"), type_a());
    f.seed(&row, &row.value()).await;
    expect_exit(&f.run(&["migrate"]).await, Exit::Success);

    let again = f.run(&["migrate"]).await;

    expect_exit(&again, Exit::Success);
    assert!(again.out.contains("already done"), "{}", again.out);
    assert_eq!(type_of(&f, &row).await, type_a_v2());
}

#[tokio::test]
async fn discard_values_remaps_the_types_and_suppresses_every_row() {
    let f = Fixture::sqlite().await;
    f.old.remove(Uuid::nil(), "cfs-internal-fence-key", None);
    let dir = tempfile::tempdir().unwrap();
    let file = write_map(dir.path(), &format!("{CUSTOM_OLD} = {CUSTOM_NEW}\n"));
    let (old, new) = custom();
    let rows = [
        typed(Row::valued(1, tenant(1), "a"), type_a()),
        typed(Row::valued(2, tenant(1), "b"), old),
        typed(Row::valued(3, tenant(2), "c"), type_b()),
    ];
    for row in &rows {
        f.insert(row).await;
    }

    let run = f
        .run(&["migrate", "--discard-values", "--type-map", &file])
        .await;

    expect_exit(&run, Exit::Success);
    for (row, ty) in rows.iter().zip([type_a_v2(), new, type_b_v2()]) {
        let (status, version, fallback, _) = f.secret(row.id).await.unwrap();
        assert_eq!(
            (status, version, fallback),
            (4, None, 2),
            "{}",
            row.reference
        );
        assert_eq!(type_of(&f, row).await, ty);
    }
}

#[tokio::test]
async fn discard_values_stops_on_an_unknown_type_too() {
    let f = Fixture::sqlite().await;
    f.old.remove(Uuid::nil(), "cfs-internal-fence-key", None);
    let row = typed(Row::valued(1, tenant(1), "a"), Uuid::from_u128(0xdead));
    f.insert(&row).await;

    let run = f.run(&["migrate", "--discard-values"]).await;

    expect_exit(&run, Exit::Decision);
    assert!(run.out.contains("UNKNOWN TYPE"), "{}", run.out);
    // Nothing was changed: the gear's schema is not migrated yet.
    assert_eq!(f.phase().await, "schema");
    assert_eq!(f.history().await, ["m0001_initial_schema"]);
}

#[tokio::test]
async fn parsing_a_map_gives_the_pairs_in_file_order() {
    let pairs = parse_type_map(&format!("{CUSTOM_OLD} = {CUSTOM_NEW}")).unwrap();
    assert_eq!(pairs.len(), 1);
    assert_eq!((pairs[0].old, pairs[0].new), custom());
}
