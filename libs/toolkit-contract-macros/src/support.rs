//! Shared helpers used by every macro in this crate.
//!
//! The argument grammar of `#[toolkit::provides]` / `#[toolkit::consumes]`,
//! the contract-type suffix rule and the version-marker rule live in
//! `toolkit_macro_model` (ADR `docs/adrs/toolkit/0006-toolkit-shared-macro-model.md`).

use proc_macro2::TokenStream;
use quote::quote;
use syn::Ident;

const CONTRACT_PKG: &str = "cf-gears-toolkit-contract";
const CONTRACT_LIB: &str = "toolkit_contract";

/// Resolve the path that user code uses to refer to the `toolkit_contract`
/// crate. Falls back to `::toolkit::contract_support` when the contract crate
/// is reachable only through the umbrella `toolkit` re-export.
pub fn contract_support_path() -> TokenStream {
    for package_name in [CONTRACT_PKG, "toolkit-contract"] {
        if let Ok(found) = proc_macro_crate::crate_name(package_name) {
            return match found {
                proc_macro_crate::FoundCrate::Itself => quote!(::toolkit_contract),
                proc_macro_crate::FoundCrate::Name(name) => {
                    let pkg_normalized = CONTRACT_PKG.replace('-', "_");
                    let effective = if name == pkg_normalized {
                        CONTRACT_LIB
                    } else {
                        &name
                    };
                    let ident = syn::Ident::new(effective, proc_macro2::Span::call_site());
                    quote!(::#ident)
                }
            };
        }
    }

    quote!(::toolkit::contract_support)
}

/// Parse `#[circuit_breaker(skip)]` on a projection method. `skip` is the
/// only argument: thresholds are deployment config, not contract.
pub fn parse_circuit_breaker_skip(attr: &syn::Attribute) -> syn::Result<()> {
    let arg: Ident = attr.parse_args().map_err(|_| {
        syn::Error::new_spanned(
            attr,
            "expected `#[circuit_breaker(skip)]`; breaker thresholds are set in \
             `clients.consumes.<dep>.circuit_breaker`, not on the contract",
        )
    })?;
    if arg == "skip" {
        Ok(())
    } else {
        Err(syn::Error::new_spanned(
            arg,
            "unknown `circuit_breaker` argument; the only one is `skip`",
        ))
    }
}
