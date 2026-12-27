//! Addresses for `Location`.

use axum::http::Uri;
use uuid::Uuid;

/// How every path of this gear begins.
const BASE: &str = "/account-management/v1/";

/// The address of the resource behind the route `path`, for the client that has sent
/// `request`. `ids` are the values of the placeholders in `path`.
///
/// `request` is the original URI. It has the prefix of the gateway, and neither the
/// routes of a gear nor the URI after the gateway do. An address without it would
/// lead the client to a 404.
///
/// Nothing else comes from the URI, because a client can write an id in more than one
/// way, and a resource has one address.
pub fn address_of(request: &Uri, path: &str, ids: &[(&str, Uuid)]) -> String {
    let requested = request.path();
    let prefix = requested.rfind(BASE).map_or("", |end| &requested[..end]);
    let path = ids.iter().fold(path.to_owned(), |path, (name, id)| {
        path.replace(&format!("{{{name}}}"), &id.to_string())
    });
    format!("{prefix}{path}")
}
