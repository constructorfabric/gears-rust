use std::collections::HashSet;

use sea_orm::Iterable;
use sea_orm_migration::sea_orm::{self, DatabaseBackend, IdenStatic};
use task_engine_sdk::{TaskState, WaitConditionState, WaitKind};

use super::*;
use crate::infra::storage::entity;

const BACKENDS: [DatabaseBackend; 3] = [
    DatabaseBackend::Postgres,
    DatabaseBackend::MySql,
    DatabaseBackend::Sqlite,
];

#[test]
fn the_codes_in_index_predicates_are_the_contracts_codes() {
    assert_eq!(TaskState::Scheduled.code(), Some(STATE_SCHEDULED));
    assert_eq!(TaskState::Queued.code(), Some(STATE_QUEUED));
    assert_eq!(
        task_engine_sdk::Urgency::Critical.code(),
        Some(URGENCY_CRITICAL)
    );
    assert_eq!(TaskState::Claimed.code(), Some(STATE_CLAIMED));
    assert_eq!(TaskState::Running.code(), Some(STATE_RUNNING));
    assert_eq!(WaitKind::Event.code(), Some(WAIT_KIND_EVENT));
    assert_eq!(WaitConditionState::Pending.code(), Some(WAIT_STATE_PENDING));

    let filter_of = |table: &str, index: &str| {
        TABLES
            .iter()
            .find(|t| t.name == table)
            .and_then(|t| t.indexes.iter().find(|i| i.name == index))
            .and_then(|i| i.filter)
    };
    assert_eq!(
        filter_of("te_task_state", "ix_te_task_state_assignment_deadline"),
        Some(format!("state_code = {STATE_CLAIMED}").as_str())
    );
    assert_eq!(
        filter_of("te_task_state", "ix_te_task_state_execution_deadline"),
        Some(format!("state_code = {STATE_RUNNING}").as_str())
    );
    assert_eq!(
        filter_of("te_task_state", "ix_te_task_state_critical"),
        Some(format!("state_code = {STATE_QUEUED} AND urgency_code = {URGENCY_CRITICAL}").as_str())
    );
    assert_eq!(
        filter_of("te_task_state", "ix_te_task_state_run_after"),
        Some(format!("state_code = {STATE_SCHEDULED}").as_str())
    );
    assert_eq!(
        filter_of("te_wait_conditions", "ix_te_waits_event_subject"),
        Some(
            format!("kind_code = {WAIT_KIND_EVENT} AND state_code = {WAIT_STATE_PENDING}").as_str()
        )
    );
    assert_eq!(
        filter_of("te_wait_conditions", "ix_te_waits_timeout"),
        Some(format!("state_code = {WAIT_STATE_PENDING}").as_str())
    );
    assert_eq!(
        filter_of("te_timers", "ix_te_timers_claim_until"),
        Some(format!("status_code = {TIMER_STATUS_CLAIMED}").as_str())
    );
}

#[test]
fn every_table_is_well_formed() {
    let mut table_names = HashSet::new();
    let mut index_names = HashSet::new();
    for table in TABLES {
        assert!(table_names.insert(table.name), "{} is repeated", table.name);
        assert!(table.name.starts_with("te_"));
        let columns: HashSet<&str> = table.columns.iter().map(|c| c.name).collect();
        assert_eq!(
            columns.len(),
            table.columns.len(),
            "{}: a column is repeated",
            table.name
        );
        assert!(!table.primary_key.is_empty(), "{}", table.name);
        for column in table.primary_key {
            let col = table.columns.iter().find(|c| c.name == *column);
            assert!(col.is_some_and(|c| !c.nullable), "{}.{column}", table.name);
        }
        assert_eq!(
            table.ring,
            columns.contains("ring_slot") && table.name != "te_ring_state"
        );
        if table.ring {
            assert!(table.primary_key.contains(&"ring_slot"), "{}", table.name);
            let slot_index = table
                .indexes
                .iter()
                .any(|i| i.columns.first() == Some(&"ring_slot"));
            assert!(
                slot_index,
                "{}: recycling a slot needs an index",
                table.name
            );
        }
        for index in table.indexes {
            assert!(index_names.insert(index.name), "{} is repeated", index.name);
            for column in index
                .columns
                .iter()
                .chain(index.mysql_columns.unwrap_or(&[]))
            {
                assert!(columns.contains(column), "{}: {column}", index.name);
            }
            assert!(
                index.mysql_columns.is_none() || index.filter.is_some(),
                "{}",
                index.name
            );
            if let Some(filter) = index.filter {
                let named = filter
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|word| word.chars().next().is_some_and(|c| c.is_ascii_lowercase()));
                for word in named {
                    assert!(
                        columns.contains(word),
                        "{}: `{word}` in the filter",
                        index.name
                    );
                }
            }
        }
    }
}

#[test]
fn ring_tables_have_a_retained_twin() {
    let tables = all_tables();
    let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
    for ring in [
        "te_tasks",
        "te_task_results",
        "te_task_entries",
        "te_events",
        "te_task_notes",
    ] {
        assert!(
            names.contains(&format!("{ring}_retained").as_str()),
            "{ring}"
        );
    }
    assert_eq!(tables.iter().filter(|t| t.retained).count(), 5);
    assert_eq!(tables.len(), TABLES.len() + 5);
    assert!(!names.contains(&"te_task_state_retained"));
    let unique: HashSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len());
}

#[test]
fn a_partial_index_has_its_filter_everywhere_but_on_mysql() {
    let table = TABLES
        .iter()
        .find(|t| t.name == "te_task_state")
        .expect("the table exists");
    let held = table
        .indexes
        .iter()
        .find(|i| i.name == "ix_te_task_state_parent_held")
        .expect("the index exists");
    assert_eq!(
        create_index_sql("te_task_state", held, DatabaseBackend::Postgres),
        "CREATE INDEX \"ix_te_task_state_parent_held\" ON \"te_task_state\" \
         (\"parent_task_id\", \"priority\", \"created_at\", \"task_id\") WHERE held_reason IS NOT NULL"
    );
    assert_eq!(
        create_index_sql("te_task_state", held, DatabaseBackend::Sqlite),
        create_index_sql("te_task_state", held, DatabaseBackend::Postgres)
    );
    assert_eq!(
        create_index_sql("te_task_state", held, DatabaseBackend::MySql),
        "CREATE INDEX `ix_te_task_state_parent_held` ON `te_task_state` \
         (`parent_task_id`, `held_reason`, `priority`, `created_at`, `task_id`)"
    );
    for table in all_tables() {
        for index in table.spec.indexes {
            let sql = create_index_sql(&table.name, index, DatabaseBackend::MySql);
            assert!(!sql.contains("WHERE"), "{sql}");
        }
    }
}

#[test]
fn index_names_of_a_retained_table_do_not_clash() {
    let mut names = HashSet::new();
    for table in all_tables() {
        for index in table.spec.indexes {
            assert!(
                names.insert(index_name(&table.name, index)),
                "{}",
                index.name
            );
        }
    }
}

#[test]
fn every_table_builds_on_every_backend() {
    for backend in BACKENDS {
        for table in all_tables() {
            let sql = backend.build(&create_table(&table, backend)).to_string();
            assert!(sql.contains(&table.name), "{sql}");
            assert!(sql.to_uppercase().contains("PRIMARY KEY"), "{sql}");
        }
    }
    let tasks = all_tables()
        .into_iter()
        .find(|t| t.name == "te_tasks")
        .expect("exists");
    let mysql = DatabaseBackend::MySql
        .build(&create_table(&tasks, DatabaseBackend::MySql))
        .to_string();
    assert!(mysql.contains("longblob"), "{mysql}");
    assert!(mysql.contains("timestamp(6)"), "{mysql}");
    let postgres = DatabaseBackend::Postgres
        .build(&create_table(&tasks, DatabaseBackend::Postgres))
        .to_string();
    assert!(
        postgres.contains("bytea") && postgres.contains("jsonb"),
        "{postgres}"
    );
    assert_eq!(
        storage_parameters_sql(DatabaseBackend::Sqlite),
        Vec::<String>::new()
    );
    assert_eq!(
        storage_parameters_sql(DatabaseBackend::MySql),
        Vec::<String>::new()
    );
    assert!(storage_parameters_sql(DatabaseBackend::Postgres)[0].contains("fillfactor = 80"));
}

fn columns_of<E>(entity: E) -> (String, Vec<&'static str>)
where
    E: sea_orm::EntityTrait,
    E::Column: IdenStatic,
{
    (
        entity.table_name().to_owned(),
        E::Column::iter().map(|c| c.as_str()).collect(),
    )
}

#[test]
fn the_entities_have_the_columns_of_the_schema() {
    let entities = vec![
        columns_of(entity::background_state::Entity),
        columns_of(entity::concurrency_slot::Entity),
        columns_of(entity::dedup::Entity),
        columns_of(entity::dependency::Entity),
        columns_of(entity::event::Entity),
        columns_of(entity::queue_hold::Entity),
        columns_of(entity::ring_state::Entity),
        columns_of(entity::task::Entity),
        columns_of(entity::task_entry::Entity),
        columns_of(entity::task_notes::Entity),
        columns_of(entity::task_result::Entity),
        columns_of(entity::task_state::Entity),
        columns_of(entity::tenant_concurrency_slot::Entity),
        columns_of(entity::tenant_queue_backlog::Entity),
        columns_of(entity::tenant_wait_counter::Entity),
        columns_of(entity::timer::Entity),
        columns_of(entity::wait_condition::Entity),
        columns_of(entity::worker_session::Entity),
    ];
    let mapped: HashSet<&str> = entities.iter().map(|(table, _)| table.as_str()).collect();
    let expected: HashSet<&str> = entity::ENTITY_TABLES.iter().copied().collect();
    assert_eq!(mapped, expected);
    assert_eq!(
        mapped,
        TABLES.iter().map(|t| t.name).collect::<HashSet<_>>()
    );
    for (table, columns) in &entities {
        let spec = TABLES
            .iter()
            .find(|t| t.name == table)
            .expect("the table is in the schema");
        let in_schema: Vec<&str> = spec.columns.iter().map(|c| c.name).collect();
        assert_eq!(columns, &in_schema, "{table}");
    }
}

#[test]
fn a_reason_the_service_accepts_fits_its_column() {
    use crate::domain::service::queues::HOLD_REASON_MAX_CHARS;
    use crate::domain::service::tasks::PAUSE_REASON_MAX_CHARS;

    let length_of = |table: &str, column: &str| {
        TABLES
            .iter()
            .find(|t| t.name == table)
            .and_then(|t| t.columns.iter().find(|c| c.name == column))
            .and_then(|c| match c.ty {
                Ty::Str(length) => usize::try_from(length).ok(),
                _ => None,
            })
    };
    assert_eq!(
        length_of("te_task_state", "pause_reason"),
        Some(PAUSE_REASON_MAX_CHARS)
    );
    assert_eq!(
        length_of("te_queue_holds", "reason"),
        Some(HOLD_REASON_MAX_CHARS)
    );
}

#[test]
fn the_longest_name_the_configuration_allows_fits_its_column() {
    let name = TABLES
        .iter()
        .find(|t| t.name == "te_tasks")
        .and_then(|t| t.columns.iter().find(|c| c.name == "name"))
        .map(|c| c.ty);
    assert_eq!(name, Some(Ty::Str(crate::config::NAME_COLUMN_CHARS)));
}
