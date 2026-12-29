//! The two forms of a REST projection side by side.
//!
//! - `<sdk>` modules, from `build.rs`: the contracts of the six migration
//!   targets redeclared with `#[toolkit::contract(..., rest(...))]`.
//! - [`payment_v2`]: the opposite direction. API Contracts v2 is already
//!   declared in the combined form; this is its former standalone projection.
//!
//! `tests/parity.rs` compares both forms. Remove a target here once its SDK
//! has migrated.
#![allow(
    unused_imports,
    clippy::missing_errors_doc,
    clippy::wildcard_imports,
    rustdoc::broken_intra_doc_links
)]

use toolkit_odata::filter::{FieldKind, FilterField};

include!(concat!(env!("OUT_DIR"), "/twins.rs"));

/// `$orderby` fields of a License Enforcement list. The gear keeps these two
/// types private; a migration moves them to the SDK.
macro_rules! id_order_field {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            /// Item id.
            Id,
        }

        impl FilterField for $name {
            const FIELDS: &'static [Self] = &[Self::Id];

            fn name(&self) -> &'static str {
                "id"
            }

            fn kind(&self) -> FieldKind {
                FieldKind::Uuid
            }
        }
    };
}

id_order_field! {
    /// `$orderby` fields of `GET /grants`.
    GrantOrderField
}
id_order_field! {
    /// `$orderby` fields of `GET /packs`.
    PackOrderField
}

/// API Contracts v2 as it was declared before the combined form.
pub mod payment_v2 {
    use api_contracts_sdk::models::{ChargeV2Request, ChargeV2Response, Invoice};
    use toolkit_canonical_errors::CanonicalError;
    use toolkit_security::SecurityContext;

    /// The base trait of v2, without REST metadata.
    #[toolkit::contract(gear = "api-contracts", version = "v2")]
    pub trait PaymentApiV2: Send + Sync {
        /// Charge a payment.
        #[idempotency(IdempotentWrite)]
        async fn charge(
            &self,
            ctx: SecurityContext,
            req: ChargeV2Request,
        ) -> Result<ChargeV2Response, CanonicalError>;

        /// Get an invoice by ID.
        #[idempotency(SafeRead)]
        async fn get_invoice(
            &self,
            ctx: SecurityContext,
            invoice_id: String,
        ) -> Result<Invoice, CanonicalError>;
    }

    /// The projection of v2 as a trait of its own.
    #[toolkit::rest_contract(base_path = "/api-contracts/v2", require_full_coverage)]
    pub trait PaymentApiV2Rest: PaymentApiV2 {
        /// Charge a payment.
        #[post("/payments/charge")]
        #[retryable]
        async fn charge(
            &self,
            ctx: SecurityContext,
            req: ChargeV2Request,
        ) -> Result<ChargeV2Response, CanonicalError>;

        /// Get an invoice by ID.
        #[get("/invoices/{invoice_id}")]
        #[retryable]
        async fn get_invoice(
            &self,
            ctx: SecurityContext,
            invoice_id: String,
        ) -> Result<Invoice, CanonicalError>;
    }
}
