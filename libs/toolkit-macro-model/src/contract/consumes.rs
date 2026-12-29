//! `#[toolkit::consumes(...)]`: which contracts a gear consumes, from which
//! provider, over which transport.
//!
//! `contract = path` names one contract; `contract = [sdk::Api, sdk::OtherApi(from
//! = "other", resolving_client = ...)]` names several. A top-level `from` or
//! `transport` applies to every entry unless the entry sets its own;
//! `resolving_client` names one contract, so with several it goes on the entry.
//! `transport` is `rest` (the default) or `grpc`.
//!
//! The owner of the client, used as the config key
//! `gears.<owner>.clients.consumes.<dep>`, is the `name` of a
//! `#[toolkit::gear]` written below this attribute, else the kebab-case of the
//! struct ident ([`owner_gear`]).
//!
//! ```
//! use toolkit_macro_model::contract::consumes::{ConsumesDecl, Transport};
//!
//! let decl: ConsumesDecl = syn::parse_quote!(
//!     from = "registry",
//!     contract = [sdk::PlatformApi, sdk::TenantApi(from = "tenants", transport = grpc)],
//! );
//! let [platform, tenant] = decl.contracts.as_slice() else { unreachable!() };
//! assert_eq!((platform.from.as_str(), platform.transport), ("registry", Transport::Rest));
//! assert_eq!((tenant.from.as_str(), tenant.transport), ("tenants", Transport::Grpc));
//! ```

use heck::ToKebabCase;
use quote::{ToTokens, format_ident};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Attribute, Expr, ExprLit, Ident, Lit, Meta, Path, Token};

use crate::anchor::Anchor;
use crate::args::{ContractArgs, expr_into_path, expr_into_string};
use crate::paths;

/// A parsed `#[toolkit::consumes(...)]` attribute: one entry per contract.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ConsumesDecl {
    /// Consumed contracts in declaration order; never empty.
    pub contracts: Vec<ConsumedContract>,
}

/// One consumed contract, with the top-level defaults applied.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ConsumedContract {
    /// Path of the contract trait being consumed.
    pub contract: Path,
    /// Name of the providing gear (`from = "..."`), verbatim: it is a
    /// directory lookup key.
    pub from: String,
    /// Override for the resolving-client path.
    ///
    /// The default ([`ConsumedContract::resolving_client_path`]) assumes the
    /// SDK re-exports the resolving client at the same module level as the
    /// base contract trait.
    pub resolving_client: Option<Path>,
    /// Transport the client talks to the provider over.
    pub transport: Transport,
}

/// The transport of a consumed contract's client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Transport {
    /// `<Contract>RestResolvingClient`, resolved by gear name. The default.
    #[default]
    Rest,
    /// `<Contract>GrpcResolvingClient`, resolved by gRPC service name.
    Grpc,
}

impl Transport {
    /// Suffix of the default resolving client for this transport.
    #[must_use]
    pub const fn resolving_client_suffix(self) -> &'static str {
        match self {
            Transport::Rest => "RestResolvingClient",
            Transport::Grpc => "GrpcResolvingClient",
        }
    }
}

impl ConsumedContract {
    /// The contract trait name.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn contract_ident(&self) -> syn::Result<Ident> {
        paths::contract_ident(&self.contract)
    }

    /// `resolving_client`, or `<parent>::<Contract>RestResolvingClient`
    /// (`GrpcResolvingClient` for gRPC), mirroring how `#[toolkit::rest_contract]`
    /// and `#[toolkit::grpc_contract]` name it.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn resolving_client_path(&self) -> syn::Result<Path> {
        if let Some(path) = &self.resolving_client {
            return Ok(path.clone());
        }
        let contract_ident = self.contract_ident()?;
        let suffix = self.transport.resolving_client_suffix();
        paths::sibling(&self.contract, &format_ident!("{contract_ident}{suffix}"))
    }
}

fn expr_into_transport(value: &syn::Expr, key: &Ident) -> syn::Result<Transport> {
    let name = match value {
        syn::Expr::Path(p) if p.qself.is_none() => p.path.get_ident().map(ToString::to_string),
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) => Some(s.value()),
        _ => None,
    };
    match name.as_deref() {
        Some("rest") => Ok(Transport::Rest),
        Some("grpc") => Ok(Transport::Grpc),
        _ => Err(syn::Error::new_spanned(
            value,
            format!("`{key}` is `rest` or `grpc`"),
        )),
    }
}

impl Parse for ConsumesDecl {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        Self::parse_anchored(input, &Anchor::CallSite)
    }
}

impl ConsumesDecl {
    /// Parse the arguments; errors about the attribute as a whole go to `anchor`.
    fn parse_anchored(input: ParseStream, anchor: &Anchor) -> syn::Result<Self> {
        let args: ContractArgs = input.parse()?;

        let mut from: Option<String> = None;
        let mut resolving_client: Option<Path> = None;
        let mut transport = Transport::default();
        for kv in &args.rest {
            match kv.key.to_string().as_str() {
                "from" => from = Some(expr_into_string(kv.value.clone(), &kv.key)?),
                "transport" => transport = expr_into_transport(&kv.value, &kv.key)?,
                "resolving_client" => {
                    args.check_per_contract_key(&kv.key)?;
                    resolving_client = Some(expr_into_path(kv.value.clone(), &kv.key)?);
                }
                other => {
                    return Err(syn::Error::new(
                        kv.key.span(),
                        format!("unknown #[toolkit::consumes] arg `{other}`"),
                    ));
                }
            }
        }
        args.require_contract(anchor)?;

        let mut contracts = Vec::with_capacity(args.contracts.len());
        for entry in &args.contracts {
            let mut entry_from = from.clone();
            let mut entry_resolving_client = resolving_client.clone();
            let mut entry_transport = transport;
            for kv in &entry.opts {
                match kv.key.to_string().as_str() {
                    "from" => entry_from = Some(expr_into_string(kv.value.clone(), &kv.key)?),
                    "transport" => entry_transport = expr_into_transport(&kv.value, &kv.key)?,
                    "resolving_client" => {
                        entry_resolving_client = Some(expr_into_path(kv.value.clone(), &kv.key)?);
                    }
                    other => {
                        return Err(syn::Error::new(
                            kv.key.span(),
                            format!("unknown #[toolkit::consumes] arg `{other}`"),
                        ));
                    }
                }
            }
            let from = entry_from.ok_or_else(|| {
                args.error_at(
                    entry,
                    anchor,
                    "missing required arg `from = \"provider-gear-name\"`",
                )
            })?;
            contracts.push(ConsumedContract {
                contract: entry.path.clone(),
                from,
                resolving_client: entry_resolving_client,
                transport: entry_transport,
            });
        }
        Ok(Self { contracts })
    }

    /// Rules that need the attributes still on the struct when this one
    /// expands (`visible`, the ones written below it): a contract consumed by
    /// another `#[toolkit::consumes]` there is an error, because the gear would
    /// get one client for both. The topmost of any pair reports it.
    ///
    /// An attribute in `visible` that does not parse is skipped; it reports
    /// its own error when it expands.
    ///
    /// # Errors
    /// At the duplicated contract path.
    pub fn check_item(&self, visible: &[Attribute]) -> syn::Result<()> {
        let below: std::collections::HashSet<String> = visible
            .iter()
            .filter(|a| super::is_contract_attribute(a, "consumes"))
            .filter_map(|a| a.parse_args::<ConsumesDecl>().ok())
            .flat_map(|other| other.contracts)
            .map(|c| c.contract.to_token_stream().to_string())
            .collect();
        for c in &self.contracts {
            if below.contains(&c.contract.to_token_stream().to_string()) {
                return Err(syn::Error::new_spanned(
                    &c.contract,
                    "contract is consumed by another #[toolkit::consumes] on this struct; \
                     a gear gets one client per contract",
                ));
            }
        }
        Ok(())
    }

    /// Read a `#[toolkit::consumes(...)]` attribute from source; `visible` are
    /// the attributes written below it (see [`ConsumesDecl::check_item`]).
    ///
    /// # Errors
    /// The first argument or item rule the declaration breaks. An error about
    /// the attribute as a whole (no `contract`, a single-form missing `from`) is
    /// located at the attribute.
    pub fn from_attribute(attr: &Attribute, visible: &[Attribute]) -> syn::Result<Self> {
        let anchor = Anchor::of(attr);
        let decl =
            attr.parse_args_with(|input: ParseStream| Self::parse_anchored(input, &anchor))?;
        decl.check_item(visible)?;
        Ok(decl)
    }
}

/// The gear that owns the clients of a `#[toolkit::consumes]` on the struct
/// `ident`, given the attributes still on the struct when it expands
/// (`visible`, the ones written below it).
///
/// The runtime keys `gears.<owner>.clients.consumes.<dep>` on this name, so it
/// is the gear name, not the Rust type name: the string `name` of a
/// `#[toolkit::gear]` in `visible`, else the kebab-case of `ident`
/// (`#[toolkit::gear(name = ...)]` must then match it).
///
/// Only `name` is read. Other arguments are skipped, not validated, whether
/// `key = expr` or `key(...)`: `toolkit-macros` and `toolkit-contract-macros`
/// can resolve different versions of this crate, and a gear argument this
/// version does not know must not move the runtime key to the struct ident.
/// [`GearDecl`](crate::gear::GearDecl) and
/// [`read_struct`](crate::source::read_struct) stay strict.
#[must_use]
pub fn owner_gear(ident: &Ident, visible: &[Attribute]) -> String {
    visible
        .iter()
        .filter(|attr| crate::gear::is_gear_attribute(attr))
        .find_map(declared_gear_name)
        .unwrap_or_else(|| ident.to_string().to_kebab_case())
}

/// The string `name` of a gear attribute, skipping every other argument.
///
/// Arguments are read as `syn::Meta`, as [`GearDecl`](crate::gear::GearDecl)
/// reads them, so any `key = expr`, `key(...)`, `key[...]` or `key{...}` is
/// skipped. A `name` that is not a string literal gives `None`.
fn declared_gear_name(attr: &Attribute) -> Option<String> {
    let args = attr
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?;
    let name = args.into_iter().find_map(|arg| match arg {
        Meta::NameValue(nv) if nv.path.is_ident("name") => Some(nv.value),
        _ => None,
    })?;
    match name {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => Some(s.value()),
        _ => None,
    }
}
