//! `OData` integration for `SeaORM` with security-scoped pagination.
//!
//! This gear provides `SeaORM`-specific adapters for `OData` queries:
//! - `OData` filter compilation to `SeaORM` conditions (legacy `FieldMap` and new `FilterNode`)
//! - Cursor-based pagination with `OData` ordering
//! - Security-scoped pagination via `OPager` builder
//!
//! # Filter DSL
//!
//! The core filter types (`FilterField`, `FilterNode`, `FilterOp`, `FieldKind`) are defined
//! in `toolkit-odata` as part of the `OData` protocol contract. Import them from:
//! ```ignore
//! use toolkit_odata::filter::{FilterField, FilterNode, FilterOp, FieldKind};
//! ```
//!
//! # Gears
//!
//! - `core`: Core `OData` to `SeaORM` translation (filters, cursors, ordering) - legacy `FieldMap` based
//! - `sea_orm_filter`: Type-safe mapping from `FilterNode<F>` to `SeaORM` conditions
//! - `pager`: Fluent builder for secure + `OData` pagination

// Core OData functionality (legacy FieldMap-based)
mod core;

// SeaORM-specific filter mapping
pub mod sea_orm_filter;

// Fluent pagination builder
pub mod pager;

// Re-export all public items from core (legacy API)
pub use core::*;

// Re-export SeaORM filter mapping and pagination
pub use sea_orm_filter::{
    FieldToColumn, FilterConditionError, FilterPredicate, LimitCfg, ODataFieldMapping,
    encode_cursor_value, filter_node_to_condition, filter_node_to_condition_with,
    filter_predicate_to_condition, paginate_odata, parse_cursor_value,
};
