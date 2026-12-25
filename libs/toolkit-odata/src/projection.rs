//! Typed `$select`: a consumer names the fields it needs as a struct and gets
//! pages of that struct, from a local call or over HTTP.
//!
//! The author of an SDK describes once which fields of an operation can be
//! selected, with [`selectable_fields!`](crate::selectable_fields). A consumer
//! derives [`Projection`] (`toolkit_odata_macros::Projection`) on its struct;
//! unknown names, other types and empty structs do not compile.
//!
//! A local call reads the fields from full rows ([`local_query`],
//! [`project_page`]). A REST call sends `$select` and decodes the partial rows
//! ([`remote_query`], [`decode_page`]). Both give the same page.

use serde::de::DeserializeOwned;
/// An item as the provider sent it, with the selected keys only.
pub use serde_json::Value as PartialItem;
use toolkit_canonical_errors::CanonicalError;

use crate::errors::OdataError;
use crate::{ODataOrderBy, ODataQuery, Page, short_filter_hash};

/// The selectable fields of one operation, declared with
/// [`selectable_fields!`](crate::selectable_fields).
pub trait SelectableFields {
    /// The full item that a local call returns.
    type Row;
}

/// One selectable field: its name in `$select`, which is also its place in the
/// JSON item, its type, and how to read it from the full item.
pub struct SelectableField<R, T> {
    path: &'static str,
    read: fn(&R) -> T,
    omitted: Option<fn() -> T>,
}

impl<R, T> SelectableField<R, T> {
    /// A field at the dotted `path` that `read` takes from the full item.
    #[must_use]
    pub const fn new(path: &'static str, read: fn(&R) -> T) -> Self {
        Self {
            path,
            read,
            omitted: None,
        }
    }

    /// The name in `$select`.
    #[must_use]
    pub const fn path(&self) -> &'static str {
        self.path
    }

    /// The value in a full item.
    #[must_use]
    pub fn read(&self, row: &R) -> T {
        (self.read)(row)
    }
}

impl<R, T> SelectableField<R, Option<T>> {
    /// The provider leaves the key out instead of sending `null`. Without this
    /// a missing key is an error even for an `Option`.
    #[must_use]
    pub const fn none_when_omitted(self) -> Self {
        Self {
            path: self.path,
            read: self.read,
            omitted: Some(|| None),
        }
    }
}

impl<R, T: DeserializeOwned> SelectableField<R, T> {
    /// The value in a partial JSON item.
    ///
    /// # Errors
    ///
    /// [`ProjectionError`] when the key or an object around it is missing, or
    /// the value has another type.
    pub fn decode(&self, item: &PartialItem) -> Result<T, ProjectionError> {
        let missing = ProjectionError::Missing(self.path);
        let (parents, key) = match self.path.rsplit_once('.') {
            Some((parents, key)) => (Some(parents), key),
            None => (None, self.path),
        };
        let mut object = item;
        for parent in parents.into_iter().flat_map(|p| p.split('.')) {
            object = object.get(parent).ok_or(missing)?;
        }
        if !object.is_object() {
            return Err(ProjectionError::Invalid(self.path));
        }
        match (object.get(key), self.omitted) {
            (Some(value), _) => {
                T::deserialize(value).map_err(|_| ProjectionError::Invalid(self.path))
            }
            (None, Some(omitted)) => Ok(omitted()),
            (None, None) => Err(missing),
        }
    }
}

/// A partial item that does not hold a selected field. The value is left out:
/// it comes from another process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProjectionError {
    /// The provider did not send the field.
    #[error("selected field `{0}` is missing")]
    Missing(&'static str),
    /// The provider sent a value of another type.
    #[error("selected field `{0}` has an unexpected value")]
    Invalid(&'static str),
}

/// A consumer's view of the selectable fields `Fields`. Derive it.
pub trait Projection: Sized {
    /// Where the fields come from.
    type Fields: SelectableFields;

    /// The `$select` of the view, in declaration order.
    const SELECT: &'static [&'static str];

    /// The view of a full item.
    fn project(row: &<Self::Fields as SelectableFields>::Row) -> Self;

    /// The view in a partial JSON item. Other keys are ignored.
    ///
    /// # Errors
    ///
    /// [`ProjectionError`] for the first field that is missing or malformed.
    fn decode(item: &PartialItem) -> Result<Self, ProjectionError>;
}

/// The query for a local call: the one that the HTTP extractor would build from
/// the request of [`remote_query`], but for the selection, so that cursors
/// bind the filter and the order in the same way.
///
/// # Errors
///
/// `InvalidArgument` when `query` has a selection of its own, or a limit of
/// zero, which the extractor refuses too.
pub fn local_query(query: &ODataQuery) -> Result<ODataQuery, CanonicalError> {
    refuse_select(query)?;
    if query.limit == Some(0) {
        return Err(crate::Error::InvalidLimit.into());
    }
    let mut query = query.clone();
    query.filter_hash = short_filter_hash(query.filter());
    if query.cursor.is_some() {
        query.order = ODataOrderBy::empty();
    }
    Ok(query)
}

/// The query for a REST call: `query` with the `$select` of `P`.
///
/// # Errors
///
/// `InvalidArgument` when `query` has a selection of its own.
pub fn remote_query<P: Projection>(query: &ODataQuery) -> Result<ODataQuery, CanonicalError> {
    refuse_select(query)?;
    let select = P::SELECT.iter().map(|&name| name.to_owned()).collect();
    Ok(query.clone().with_select(select))
}

fn refuse_select(query: &ODataQuery) -> Result<(), CanonicalError> {
    if query.has_select() {
        return Err(OdataError::invalid_argument()
            .with_field_violation(
                "$select",
                "the result type already selects the fields",
                "INVALID_SELECT",
            )
            .create());
    }
    Ok(())
}

/// A page of full items as a page of `P`.
#[must_use]
pub fn project_page<P: Projection>(page: Page<<P::Fields as SelectableFields>::Row>) -> Page<P> {
    page.map_items(|row| P::project(&row))
}

/// A page of partial JSON items as a page of `P`.
///
/// # Errors
///
/// `Internal` when an item lacks a selected field or holds another type: the
/// provider broke the contract, and a wider request would hide it.
pub fn decode_page<P: Projection>(page: Page<PartialItem>) -> Result<Page<P>, CanonicalError> {
    let items = page
        .items
        .iter()
        .map(P::decode)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CanonicalError::internal(e.to_string()).create())?;
    Ok(Page {
        items,
        page_info: page.page_info,
    })
}

/// Declares the selectable fields of an operation.
///
/// Each entry has a Rust name, a type, the name in `$select`, and the place of
/// the value in the full item. `none_when_omitted` marks an `Option` that the
/// provider leaves out instead of sending `null`.
///
/// ```
/// struct Info { url: Option<String> }
/// pub struct Item { id: u64, info: Info }
///
/// toolkit_odata::selectable_fields! {
///     /// Fields of `GET /items`.
///     pub struct ItemFields of Item {
///         id: u64 = "id" => id;
///         url: Option<String> = "info.url" => info.url, none_when_omitted;
///     }
/// }
///
/// assert_eq!(ItemFields::url().path(), "info.url");
/// ```
#[macro_export]
macro_rules! selectable_fields {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident of $row:ty {
            $(
                $(#[$field_meta:meta])*
                $field:ident: $ty:ty = $path:literal => $($from:ident).+ $(, $omission:ident)?;
            )+
        }
    ) => {
        $(#[$meta])*
        $vis struct $name;

        impl $crate::SelectableFields for $name {
            type Row = $row;
        }

        impl $name {
            $(
                $(#[$field_meta])*
                #[doc = concat!("`", $path, "`")]
                #[must_use]
                $vis const fn $field() -> $crate::SelectableField<$row, $ty> {
                    $crate::SelectableField::<$row, $ty>::new(
                        $path,
                        |row| ::core::clone::Clone::clone(&row.$($from).+),
                    )
                    $(.$omission())?
                }
            )+
        }
    };
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "projection_tests.rs"]
mod tests;
