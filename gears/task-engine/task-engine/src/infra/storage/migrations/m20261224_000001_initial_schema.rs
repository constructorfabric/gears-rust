//! The phase 1 schema: every table and index in [`schema::TABLES`](super::schema::TABLES).

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

use super::schema;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        let conn = manager.get_connection();
        for table in schema::all_tables() {
            manager
                .create_table(schema::create_table(&table, backend))
                .await?;
            for index in table.spec.indexes {
                let sql = schema::create_index_sql(&table.name, index, backend);
                conn.execute_unprepared(&sql).await?;
            }
        }
        for sql in schema::storage_parameters_sql(backend) {
            conn.execute_unprepared(&sql).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in schema::all_tables().into_iter().rev() {
            manager
                .drop_table(
                    Table::drop()
                        .table(Alias::new(table.name))
                        .if_exists()
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}
