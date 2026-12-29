//! Account-mapping resolver (architecture §5.2). Resolves the GL target of one
//! invoice item to a `(account_class, gl_code, mapping_status)` triple, in a
//! fixed precedence: a Catalog-supplied class, overridden by a Contract-supplied
//! class when present; on a miss the line routes to `SUSPENSE` with status
//! `PENDING` (never a silent wrong-revenue mapping — an unmapped item must be
//! visibly parked, not booked to an arbitrary revenue account).
//!
//! The only class an item may name is `REVENUE` ([`check_item_class`]): an invoice
//! entry credits Revenue, Contract liability, Tax payable and Suspense (design 01a
//! §1.5), and all but Revenue are derived by the ledger, not mapped by the caller.
//!
//! Pure: a `match` on the two optional inputs carried by the item. No chart /
//! DB access here — the real `account_id` for the resolved class+stream+currency
//! is bound later by the posting glue from the provisioned chart of accounts.

use bss_ledger_sdk::{AccountClass, MappingStatus};
use toolkit_macros::domain_model;

use crate::domain::error::DomainError;
use crate::domain::invoice::builder::InvoiceItem;

/// The resolved GL target of one invoice item. Carries no `account_id`: the
/// concrete chart row is resolved by the posting glue from
/// `(account_class, currency, revenue_stream)` against the provisioned chart.
#[domain_model]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedLine {
    /// The resolved revenue (or `SUSPENSE`) account class.
    pub account_class: AccountClass,
    /// The Catalog GL code carried through to the posted line, if any.
    pub gl_code: Option<String>,
    /// `RESOLVED` when a class was found; `PENDING` when the item routed to
    /// `SUSPENSE` (an operator must reclassify before the period can close).
    pub mapping_status: MappingStatus,
}

/// Refuse a class an invoice item may not name. An item is mapped to `REVENUE`, or it
/// names no class and routes to `SUSPENSE` as `PENDING`. The deferred part of an item
/// goes to `CONTRACT_LIABILITY` through its recognition block, tax goes through the tax
/// breakdown, and every other class belongs to another flow with its own controls.
///
/// # Errors
/// [`DomainError::InvalidRequest`] naming the class.
pub fn check_item_class(class: AccountClass) -> Result<(), DomainError> {
    if class == AccountClass::Revenue {
        return Ok(());
    }
    Err(DomainError::InvalidRequest(format!(
        "an invoice item cannot be mapped to account class {}: name REVENUE, or no class to \
         route the item to SUSPENSE",
        class.as_str()
    )))
}

/// Resolve one item's GL target.
///
/// Precedence: `contract_class` (Contract override) wins when present, else
/// `catalog_class` (Catalog default). On a miss (neither present) the line
/// routes to [`AccountClass::Suspense`] with [`MappingStatus::Pending`].
///
/// # Errors
/// [`DomainError::InvalidRequest`] when the winning class is not one an item may name
/// ([`check_item_class`]). The REST boundary refuses it earlier; this covers an item
/// that did not come through it, for example an approval stored before.
pub fn resolve(item: &InvoiceItem) -> Result<MappedLine, DomainError> {
    // Contract override beats the Catalog default; either resolves RESOLVED.
    match item.contract_class.or(item.catalog_class) {
        Some(account_class) => {
            check_item_class(account_class)?;
            Ok(MappedLine {
                account_class,
                gl_code: item.gl_code.clone(),
                mapping_status: MappingStatus::Resolved,
            })
        }
        // Miss: park on SUSPENSE/PENDING rather than guess a revenue account.
        None => Ok(MappedLine {
            account_class: AccountClass::Suspense,
            gl_code: item.gl_code.clone(),
            mapping_status: MappingStatus::Pending,
        }),
    }
}

#[cfg(test)]
#[path = "mapping_tests.rs"]
mod tests;
