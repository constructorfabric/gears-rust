#![cfg(feature = "sqlite")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! What [`paginate_odata_typed`] says about a page that it could not read, and
//! that [`paginate_odata_try`] still says what it always did.

use sea_orm::entity::prelude::*;
use sea_orm::{RuntimeErr, Set};
use sea_orm_migration::prelude as mig;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::odata::sea_orm_filter::{
    PaginateOdataTryError, PaginateOdataTypedError, paginate_odata_try, paginate_odata_typed,
};
use toolkit_db::odata::{FieldToColumn, LimitCfg, ODataFieldMapping};
use toolkit_db::secure::{Db, SecureEntityExt, secure_insert};
use toolkit_db::{ConnectOpts, connect_db};
use toolkit_odata::filter::{FieldKind, FilterField};
use toolkit_odata::{Error as ODataError, ODataOrderBy, ODataQuery, SortDir};
use toolkit_security::AccessScope;
use uuid::Uuid;

mod ent {
    use sea_orm::entity::prelude::*;
    use uuid::Uuid;

    #[derive(Debug, Clone, PartialEq, Eq, DeriveEntityModel, toolkit_db::secure::Scopable)]
    #[sea_orm(table_name = "odata_typed_error")]
    #[secure(tenant_col = "tenant_id", no_resource, no_owner, no_type)]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub tenant_id: Uuid,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

struct CreateTable;

impl mig::MigrationName for CreateTable {
    fn name(&self) -> &'static str {
        "m001_create_odata_typed_error"
    }
}

#[async_trait::async_trait]
impl mig::MigrationTrait for CreateTable {
    async fn up(&self, manager: &mig::SchemaManager) -> Result<(), mig::DbErr> {
        let mut id = mig::ColumnDef::new(mig::Alias::new("id"));
        id.big_integer().not_null().auto_increment().primary_key();
        let mut tenant = mig::ColumnDef::new(mig::Alias::new("tenant_id"));
        tenant.uuid().not_null();
        let table = mig::Table::create()
            .table(mig::Alias::new("odata_typed_error"))
            .col(id)
            .col(tenant)
            .to_owned();
        manager.create_table(table).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Id;

impl FilterField for Id {
    const FIELDS: &'static [Self] = &[Self];

    fn name(&self) -> &'static str {
        "id"
    }

    fn kind(&self) -> FieldKind {
        FieldKind::I64
    }
}

struct Mapper;

impl FieldToColumn<Id> for Mapper {
    type Column = ent::Column;

    fn map_field(_field: Id) -> ent::Column {
        ent::Column::Id
    }
}

impl ODataFieldMapping<Id> for Mapper {
    type Entity = ent::Entity;

    fn extract_cursor_value(row: &ent::Model, _field: Id) -> sea_orm::Value {
        row.id.into()
    }
}

const TENANT: Uuid = Uuid::from_u128(0xA);
const LIMITS: LimitCfg = LimitCfg { default: 5, max: 5 };
const LAST: (&str, SortDir) = ("id", SortDir::Asc);

async fn database(with_table: bool) -> Db {
    let options = ConnectOpts {
        max_conns: Some(1),
        ..ConnectOpts::default()
    };
    let db = connect_db("sqlite::memory:", options)
        .await
        .expect("connect");
    if with_table {
        run_migrations_for_testing(&db, vec![Box::new(CreateTable)])
            .await
            .expect("migrate");
        let row = ent::ActiveModel {
            tenant_id: Set(TENANT),
            ..Default::default()
        };
        let conn = db.conn().expect("conn");
        secure_insert::<ent::Entity>(row, &AccessScope::for_tenant(TENANT), &conn)
            .await
            .expect("a row");
    }
    db
}

fn refuse(_row: ent::Model) -> Result<i64, &'static str> {
    Err("no such state")
}

async fn typed(db: &Db, query: &ODataQuery) -> PaginateOdataTypedError<&'static str> {
    let rows = ent::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(TENANT));
    let conn = db.conn().expect("conn");
    paginate_odata_typed::<Id, Mapper, _, _, _, _, _>(rows, &conn, query, LAST, LIMITS, refuse)
        .await
        .expect_err("no page")
}

async fn tried(db: &Db, query: &ODataQuery) -> PaginateOdataTryError<&'static str> {
    let rows = ent::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(TENANT));
    let conn = db.conn().expect("conn");
    paginate_odata_try::<Id, Mapper, _, _, _, _, _>(rows, &conn, query, LAST, LIMITS, refuse)
        .await
        .expect_err("no page")
}

#[tokio::test]
async fn an_error_of_the_database_keeps_its_type() {
    let db = database(false).await;
    let query = ODataQuery::default();

    let err = typed(&db, &query).await;
    let PaginateOdataTypedError::Db(DbErr::Query(RuntimeErr::SqlxError(driver))) = &err else {
        panic!("expected the error of the driver, got {err:?}");
    };
    let driver = driver.as_database_error().expect("the answer of SQLite");
    assert!(driver.message().contains("no such table"), "{driver}");

    let err = tried(&db, &query).await;
    let PaginateOdataTryError::OData(ODataError::Db(text)) = &err else {
        panic!("expected the text, got {err:?}");
    };
    assert!(text.contains("no such table"), "{text}");
}

#[tokio::test]
async fn a_query_that_cannot_be_used_is_no_error_of_the_database() {
    let db = database(true).await;
    let unknown = ODataOrderBy::empty().ensure_tiebreaker("nickname", SortDir::Asc);
    let query = ODataQuery::default().with_order(unknown);

    let err = typed(&db, &query).await;
    let field = match err {
        PaginateOdataTypedError::OData(ODataError::InvalidOrderByField(field)) => field,
        other => panic!("expected a refusal of the order, got {other:?}"),
    };
    assert_eq!(field, "nickname");

    let err = tried(&db, &query).await;
    assert!(
        matches!(
            err,
            PaginateOdataTryError::OData(ODataError::InvalidOrderByField(_))
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_row_that_cannot_be_mapped_gives_the_error_of_the_caller() {
    let db = database(true).await;
    let query = ODataQuery::default();

    let err = typed(&db, &query).await;
    assert!(
        matches!(err, PaginateOdataTypedError::MapError("no such state")),
        "{err:?}"
    );
    let err = tried(&db, &query).await;
    assert!(
        matches!(err, PaginateOdataTryError::MapError("no such state")),
        "{err:?}"
    );
}
