//! What a lookup of links accepts as `$filter`, and the order of its pages.
//!
//! A lookup needs exactly one of `user_id in (...)` and `group_id eq ...`. A
//! filter that says anything else is refused as a whole, because a part of it
//! that was ignored would widen the answer.

use account_management_sdk::MembershipSelector;
use toolkit_macros::domain_model;
use toolkit_odata::ast::Expr;
use toolkit_odata::filter::{
    FieldKind, FilterError, FilterField, FilterNode, FilterOp, ODataValue,
    convert_expr_to_filter_node,
};

use crate::domain::error::DomainError;

/// The fields of a link. Pages are ordered by them, and `$filter` accepts one
/// operator on each.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MembershipField {
    UserId,
    GroupId,
}

impl FilterField for MembershipField {
    const FIELDS: &'static [Self] = &[Self::UserId, Self::GroupId];

    fn name(&self) -> &'static str {
        match self {
            Self::UserId => "user_id",
            Self::GroupId => "group_id",
        }
    }

    fn kind(&self) -> FieldKind {
        FieldKind::Uuid
    }

    fn published_ops(&self) -> Option<&'static [FilterOp]> {
        Some(match self {
            Self::UserId => &[FilterOp::In],
            Self::GroupId => &[FilterOp::Eq],
        })
    }
}

/// Read the `$filter` of a lookup.
///
/// # Errors
///
/// [`DomainError::Validation`] when `filter` is missing or is not one of the
/// two forms. The detail names the part that is wrong, if there is one.
pub fn parse_selector(filter: Option<&Expr>) -> Result<MembershipSelector, DomainError> {
    let Some(filter) = filter else {
        return Err(neither_form(None));
    };
    let filter = convert_expr_to_filter_node::<MembershipField>(filter)
        .map_err(|err| neither_form(Some(&err)))?;
    selector(filter).ok_or_else(|| neither_form(None))
}

fn neither_form(why: Option<&FilterError>) -> DomainError {
    let why = why.map(|why| format!(". {why}")).unwrap_or_default();
    DomainError::Validation {
        detail: format!(
            "$filter must be `user_id in (...)` with 1 to 100 user ids, or `group_id eq ...` \
             with one group id{why}"
        ),
    }
}

fn selector(filter: FilterNode<MembershipField>) -> Option<MembershipSelector> {
    let uuid = |value| match value {
        ODataValue::Uuid(id) => Some(id),
        _ => None,
    };
    match filter {
        FilterNode::InList {
            field: MembershipField::UserId,
            values,
        } => {
            let users: Option<_> = values.into_iter().map(uuid).collect();
            users.map(MembershipSelector::Users)
        }
        FilterNode::Binary {
            field: MembershipField::GroupId,
            op: FilterOp::Eq,
            value,
        } => uuid(value).map(MembershipSelector::Group),
        _ => None,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "query_tests.rs"]
mod query_tests;
