#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
//! Typed models of the `ToolKit` attributes.
//!
//! `ToolKit` defines what `#[toolkit::gear]`, `#[toolkit::contract]`,
//! `#[toolkit::provides]` and `#[toolkit::consumes]` mean here, once. The
//! proc-macro crates (`cf-gears-toolkit-macros`,
//! `cf-gears-toolkit-contract-macros`) parse their input with this library and
//! generate code from the result. Source tools read the same declarations
//! without compiling the gear (ADR `docs/adrs/toolkit/0006-toolkit-shared-macro-model.md`).
//!
//! Every attribute goes through the same steps:
//!
//! 1. parse the arguments with `syn`, keeping their spans;
//! 2. check them against the annotated item, failing with a [`syn::Error`] at
//!    the offending token;
//! 3. apply defaults, naming rules and per-entry overrides, and return one
//!    typed record per declared entry.
//!
//! The library does no file discovery, macro expansion or code generation, and
//! it does not evaluate `cfg`: whether a build includes a declaration is the
//! caller's decision.
//!
//! - [`gear`]: `#[toolkit::gear]`, its capabilities, `lifecycle(...)` and
//!   `gts_publication(...)`.
//! - [`contract`]: contract identity (`#[toolkit::contract]`), providers
//!   ([`contract::provides`]) and consumers ([`contract::consumes`]).
//! - [`source`]: every `ToolKit` attribute on one struct, read in macro
//!   expansion order.
//!
//! ```
//! let item: syn::ItemStruct = syn::parse_quote! {
//!     #[toolkit::consumes(contract = [
//!         authz_resolver_sdk::AuthZResolverApi(from = "authz-resolver"),
//!         types_registry_sdk::PlatformTypesRegistryApi(from = "types-registry"),
//!     ])]
//!     #[toolkit::gear(name = "event-broker", capabilities = [db, rest])]
//!     pub struct EventBrokerModule;
//! };
//! let decls = toolkit_macro_model::source::read_struct(&item).unwrap();
//! let providers: Vec<_> = decls.consumers.iter().map(|c| c.contract.from.as_str()).collect();
//! assert_eq!(providers, ["authz-resolver", "types-registry"]);
//! assert!(decls.consumers.iter().all(|c| c.owner_gear == "event-broker"));
//! ```

mod anchor;
mod args;
pub mod contract;
pub mod gear;
mod paths;
pub mod source;
