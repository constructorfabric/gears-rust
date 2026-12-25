//! # toolkit-odata-macros
//!
//! Procedural macros for `OData` protocol types and schemas.
//!
//! This crate provides derive macros for generating OData-related implementations:
//! - `ODataFilterable`: Generate `FilterField` enum for server-side type-safe filtering
//! - `ODataSchema`: Generate `Schema` trait impl for client-side query building
//! - `Projection`: Select the fields of a result type with a typed `$select`
//!
//! These macros generate code referencing `toolkit-odata` types and are independent
//! of database or HTTP framework concerns.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

use proc_macro::TokenStream;
use syn::{DeriveInput, parse_macro_input};

/// Implementation of the `ODataFilterable` derive macro.
mod odata_filterable;
/// Implementation of the `ODataSchema` derive macro.
mod odata_schema;
/// Implementation of the `Projection` derive macro.
mod projection;

/// Derive macro for implementing type-safe `OData` filtering on DTOs.
///
/// Generates a `FilterField` enum implementing `toolkit_odata::filter::FilterField`.
/// This enables type-safe field references in `OData` filter expressions.
///
/// # Example
///
/// ```ignore
/// use toolkit_odata_macros::ODataFilterable;
///
/// #[derive(ODataFilterable)]
/// pub struct UserQuery {
///     #[odata(filter(kind = "Uuid"))]
///     pub id: uuid::Uuid,
///     #[odata(filter(kind = "String"))]
///     pub email: String,
///     // Filterable, but not offered or accepted in `$orderby`.
///     #[odata(filter(kind = "String", orderable = false))]
///     pub nickname: String,
/// }
/// ```
#[proc_macro_derive(ODataFilterable, attributes(odata))]
pub fn derive_odata_filterable(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    odata_filterable::expand_derive_odata_filterable(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive macro for implementing `OData` schema for client-side query building.
///
/// Generates a `Schema` trait impl and field enum for building type-safe queries.
///
/// # Example
///
/// ```ignore
/// use toolkit_odata_macros::ODataSchema;
///
/// #[derive(ODataSchema)]
/// pub struct User {
///     pub id: uuid::Uuid,
///     pub email: String,
/// }
/// ```
#[proc_macro_derive(ODataSchema, attributes(odata))]
pub fn derive_odata_schema(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    odata_schema::expand_derive_odata_schema(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive macro for a typed `$select`: the struct names the fields that the
/// consumer needs, by the names and types of the
/// `toolkit_odata::selectable_fields!` that the SDK declares.
///
/// An unknown name, another type and a struct without fields do not compile.
///
/// # Example
///
/// ```ignore
/// use toolkit_odata_macros::Projection;
///
/// #[derive(Projection)]
/// #[projection(of = ModelFields)]
/// struct ModelSummary {
///     id: uuid::Uuid,
///     name: String,
/// }
/// ```
#[proc_macro_derive(Projection, attributes(projection))]
pub fn derive_projection(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    projection::expand_derive_projection(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
