//! Unit tests for the listing error mapping shared by every listing of the
//! repositories.

use super::map_listing_error;
use crate::test_support::driver_error::{connection_lost, refused};
use toolkit_db::odata::sea_orm_filter::PaginateOdataTypedError;

#[test]
fn map_listing_error_routes_client_faults_to_validation() {
    let err = map_listing_error(
        "list_descendants",
        PaginateOdataTypedError::OData(toolkit_odata::Error::InvalidFilter("nope".to_owned())),
    );
    assert_eq!(err.code(), "validation");
    assert!(err.to_string().contains("list_descendants query rejected"));
}

#[test]
fn map_listing_error_tells_an_outage_from_a_refused_statement_without_leaking() {
    for (err, code) in [
        (connection_lost(), "service_unavailable"),
        (
            refused("57014", "canceling statement on db.internal"),
            "service_unavailable",
        ),
        (refused("42P01", "no relation on db.internal"), "internal"),
    ] {
        let err = map_listing_error("list_descendants", PaginateOdataTypedError::Db(err));
        assert_eq!(err.code(), code);
        for text in [err.to_string(), err.for_log().to_string()] {
            assert!(!text.contains("db.internal"), "{text}");
        }
    }
}
