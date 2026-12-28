//! Tests for the account-mapping resolver ([`super::resolve`]).

use super::*;
use crate::domain::invoice::builder::InvoiceItem;

/// An item with the two mapping inputs set; everything else fixed.
fn item(catalog: Option<AccountClass>, contract: Option<AccountClass>) -> InvoiceItem {
    InvoiceItem {
        amount_ex_tax: money(1000),
        deferred: money(0),
        revenue_stream: "subscription".to_owned(),
        catalog_class: catalog,
        contract_class: contract,
        gl_code: Some("4000".to_owned()),
        recognition: None,
        invoice_item_ref: None,
        sku_or_plan_ref: None,
        price_id: None,
        pricing_snapshot_ref: None,
    }
}

#[test]
fn catalog_class_is_used_when_present() {
    let m = resolve(&item(Some(AccountClass::Revenue), None)).unwrap();
    assert_eq!(m.account_class, AccountClass::Revenue);
    assert_eq!(m.mapping_status, MappingStatus::Resolved);
    assert_eq!(m.gl_code.as_deref(), Some("4000"));
}

/// Both present: the Contract override beats the Catalog default, so the override is
/// the class that decides whether the item is accepted.
#[test]
fn contract_override_wins_over_catalog() {
    let m = resolve(&item(
        Some(AccountClass::Suspense),
        Some(AccountClass::Revenue),
    ))
    .unwrap();
    assert_eq!(m.account_class, AccountClass::Revenue);
    assert_eq!(m.mapping_status, MappingStatus::Resolved);
    assert!(
        resolve(&item(
            Some(AccountClass::Revenue),
            Some(AccountClass::Unallocated),
        ))
        .is_err()
    );
}

/// An item credits REVENUE or, with no class, SUSPENSE as pending. A named SUSPENSE is
/// refused too: SUSPENSE is reached only without a class, always as pending.
#[test]
fn an_item_can_name_no_other_class() {
    for class in [
        AccountClass::Ar,
        AccountClass::CashClearing,
        AccountClass::Unallocated,
        AccountClass::ContractLiability,
        AccountClass::TaxPayable,
        AccountClass::Suspense,
        AccountClass::RefundClearing,
        AccountClass::ContraRevenue,
        AccountClass::Goodwill,
    ] {
        assert!(matches!(
            resolve(&item(Some(class), None)),
            Err(DomainError::InvalidRequest(_))
        ));
    }
}

#[test]
fn contract_class_is_used_when_only_it_is_present() {
    let m = resolve(&item(None, Some(AccountClass::Revenue))).unwrap();
    assert_eq!(m.account_class, AccountClass::Revenue);
    assert_eq!(m.mapping_status, MappingStatus::Resolved);
}

#[test]
fn miss_routes_to_suspense_pending() {
    // Neither mapping present: route to SUSPENSE/PENDING, NEVER a silent
    // wrong-revenue mapping.
    let m = resolve(&item(None, None)).unwrap();
    assert_eq!(m.account_class, AccountClass::Suspense);
    assert_eq!(m.mapping_status, MappingStatus::Pending);
    // The Catalog gl_code is still carried through for the operator's context.
    assert_eq!(m.gl_code.as_deref(), Some("4000"));
}

use bss_ledger_sdk::money::{CurrencySpec, PostedMoney};
use rust_decimal::Decimal;

/// Preserve these legacy scale-2 fixture economics as explicit major-unit money.
fn money(cents: i64) -> PostedMoney {
    PostedMoney::try_new(
        Decimal::new(cents, 2),
        CurrencySpec::try_new("USD".to_owned(), 2).unwrap(),
    )
    .unwrap()
}
