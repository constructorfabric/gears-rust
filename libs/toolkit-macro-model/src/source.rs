//! Every `ToolKit` attribute on one struct, read the way the compiler expands
//! them.
//!
//! Attribute macros expand from the top down, and each sees only the
//! attributes written below it. That decides two things a source reader must
//! reproduce: the owner of a `#[toolkit::consumes]` (a `#[toolkit::gear]`
//! written above it has already expanded and is gone), and which stacked
//! `#[toolkit::consumes]` reports a duplicate contract.
//!
//! Attributes are matched by path as the macros match them. `#[cfg_attr(...)]`
//! is not evaluated: build configuration is the caller's decision.

use syn::{Attribute, ItemStruct};

use crate::contract::consumes::{self, ConsumedContract, ConsumesDecl};
use crate::contract::is_contract_attribute;
use crate::contract::provides::{ProvidedContract, ProvidesDecl};
use crate::gear::{self, GearDecl};

/// A consumed contract together with the gear that owns its client.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Consumer {
    /// Gear the runtime registers the client for, and the config key under
    /// `gears.<owner_gear>.clients.consumes`.
    pub owner_gear: String,
    /// The consumed contract.
    pub contract: ConsumedContract,
}

/// The `ToolKit` declarations of one struct.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StructDecls {
    /// `#[toolkit::gear(...)]`, if present.
    pub gear: Option<GearDecl>,
    /// Every `#[toolkit::provides]` entry, top to bottom.
    pub providers: Vec<ProvidedContract>,
    /// Every `#[toolkit::consumes]` entry, top to bottom.
    pub consumers: Vec<Consumer>,
}

/// Read the `ToolKit` attributes of `item`.
///
/// # Errors
/// The first declaration, top to bottom, that the macro would reject, or a
/// second `#[toolkit::gear]` (each would register the struct again).
pub fn read_struct(item: &ItemStruct) -> syn::Result<StructDecls> {
    let mut decls = StructDecls {
        gear: None,
        providers: Vec::new(),
        consumers: Vec::new(),
    };
    for (index, attr) in item.attrs.iter().enumerate() {
        let visible: &[Attribute] = &item.attrs[index + 1..];
        if gear::is_gear_attribute(attr) {
            if decls.gear.is_some() {
                return Err(syn::Error::new_spanned(
                    attr,
                    "a struct carries one #[toolkit::gear]",
                ));
            }
            decls.gear = Some(GearDecl::from_attribute(attr, &item.generics)?);
        } else if is_contract_attribute(attr, "provides") {
            decls
                .providers
                .extend(ProvidesDecl::from_attribute(attr)?.contracts);
        } else if is_contract_attribute(attr, "consumes") {
            let decl = ConsumesDecl::from_attribute(attr, visible)?;
            let owner_gear = consumes::owner_gear(&item.ident, visible);
            decls
                .consumers
                .extend(decl.contracts.into_iter().map(|contract| Consumer {
                    owner_gear: owner_gear.clone(),
                    contract,
                }));
        }
    }
    Ok(decls)
}
