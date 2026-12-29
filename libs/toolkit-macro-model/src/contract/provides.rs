//! `#[toolkit::provides(...)]`: which contracts a gear provides, and over
//! which transports.
//!
//! `contract = path` names one contract; `contract = [sdk::Api(local = ...),
//! sdk::OtherApi(...)]` names several. `transports` and `policies` given at the
//! top level apply to every entry unless the entry sets its own; the other
//! keys name one contract, so with several contracts they go on the entry.
//!
//! `transports` defaults to `[local]` only when it is omitted. An explicit
//! list is taken as written: a gRPC-only provider has no local transport.
//!
//! `expose = [rest]` asks the host to mount the contract's inbound HTTP
//! routes. It is independent of `transports`, which lists outbound clients.
//! Omitted, no route is added.
//!
//! ```
//! use toolkit_macro_model::contract::provides::{ProvidesDecl, Transport};
//!
//! let decl: ProvidesDecl = syn::parse_quote!(
//!     contract = cluster_sdk::contract::ClusterCacheApi,
//!     transports = [grpc],
//! );
//! let cache = &decl.contracts[0];
//! assert_eq!(cache.transports, [Transport::Grpc]);
//! assert!(!cache.offers(Transport::Local));
//! assert_eq!(cache.config_key().unwrap(), "cluster_cache_api");
//! ```

use heck::ToSnakeCase;
use quote::format_ident;
use syn::parse::{Parse, ParseStream};
use syn::{Expr, Ident, Path};

use crate::anchor::Anchor;
use crate::args::{ContractArgs, KeyValue, expr_into_path, expr_into_string};
use crate::paths;

/// A parsed `#[toolkit::provides(...)]` attribute: one entry per contract.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProvidesDecl {
    /// Provided contracts in declaration order; never empty.
    pub contracts: Vec<ProvidedContract>,
}

/// One provided contract, with the top-level defaults applied.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProvidedContract {
    /// Path of the contract trait being provided.
    pub contract: Path,
    /// In-process factory: a function path or `self.method`. Present exactly
    /// when `transports` includes `local`.
    pub local: Option<Expr>,
    /// Transports the contract is exposed over; `[local]` when omitted.
    pub transports: Vec<Transport>,
    /// Override for the generated REST client type path.
    pub rest_client: Option<Path>,
    /// Override for the generated gRPC client type path.
    pub grpc_client: Option<Path>,
    /// Override for the path of the function returning the contract IR.
    pub ir_fn: Option<Path>,
    /// Override for the path of the REST binding function.
    pub rest_binding_fn: Option<Path>,
    /// Override for the path of the gRPC binding function.
    pub grpc_binding_fn: Option<Path>,
    /// Override for the config key the transport settings are read under.
    pub config_key: Option<String>,
    /// Policy expressions applied to the local transport, when given.
    pub policies: Option<Vec<Expr>>,
    /// Inbound protocols the host mounts for this contract; empty when omitted.
    pub expose: Vec<InboundProtocol>,
    /// Registrar of a projection whose server the provider writes. Without it
    /// an exposed contract uses the registrar its projection generated.
    pub rest_registrar: Option<Path>,
}

/// Inbound protocol a provided contract can be exposed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum InboundProtocol {
    /// HTTP routes of the REST projection.
    Rest,
}

/// Transport over which a provided contract can be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transport {
    /// In-process call through the local factory.
    Local,
    /// Remote call over REST.
    Rest,
    /// Remote call over gRPC.
    Grpc,
}

impl ProvidedContract {
    /// Whether `transport` is listed.
    #[must_use]
    pub fn offers(&self, transport: Transport) -> bool {
        self.transports.contains(&transport)
    }

    /// Whether `protocol` is listed in `expose`.
    #[must_use]
    pub fn exposes(&self, protocol: InboundProtocol) -> bool {
        self.expose.contains(&protocol)
    }

    /// The contract trait name.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn contract_ident(&self) -> syn::Result<Ident> {
        paths::contract_ident(&self.contract)
    }

    /// Key under `gears.<gear>.clients.provides` the wiring is read from:
    /// `config_key`, or the `snake_case` trait name.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn config_key(&self) -> syn::Result<String> {
        match &self.config_key {
            Some(key) => Ok(key.clone()),
            None => Ok(self.contract_ident()?.to_string().to_snake_case()),
        }
    }

    /// `ir_fn`, or `<parent>::<contract_snake>_ir`.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn ir_fn_path(&self) -> syn::Result<Path> {
        self.snake_sibling(self.ir_fn.as_ref(), "_ir")
    }

    /// `rest_client`, or `<parent>::<Contract>RestClient`.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn rest_client_path(&self) -> syn::Result<Path> {
        self.camel_sibling(self.rest_client.as_ref(), "RestClient")
    }

    /// `grpc_client`, or `<parent>::<Contract>GrpcClient`.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn grpc_client_path(&self) -> syn::Result<Path> {
        self.camel_sibling(self.grpc_client.as_ref(), "GrpcClient")
    }

    /// `rest_binding_fn`, or `<parent>::<contract_snake>_rest_http_binding`.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn rest_binding_fn_path(&self) -> syn::Result<Path> {
        self.snake_sibling(self.rest_binding_fn.as_ref(), "_rest_http_binding")
    }

    /// `grpc_binding_fn`, or `<parent>::<contract_snake>_grpc_binding`.
    ///
    /// # Errors
    /// The contract path is empty.
    pub fn grpc_binding_fn_path(&self) -> syn::Result<Path> {
        self.snake_sibling(self.grpc_binding_fn.as_ref(), "_grpc_binding")
    }

    fn camel_sibling(&self, given: Option<&Path>, suffix: &str) -> syn::Result<Path> {
        if let Some(path) = given {
            return Ok(path.clone());
        }
        let ident = self.contract_ident()?;
        paths::sibling(&self.contract, &format_ident!("{}{}", ident, suffix))
    }

    fn snake_sibling(&self, given: Option<&Path>, suffix: &str) -> syn::Result<Path> {
        if let Some(path) = given {
            return Ok(path.clone());
        }
        let snake = self.contract_ident()?.to_string().to_snake_case();
        paths::sibling(&self.contract, &format_ident!("{}{}", snake, suffix))
    }
}

/// Optional keys of one contract, before defaults are applied.
#[derive(Clone, Default)]
struct Settings {
    local: Option<Expr>,
    transports: Option<Vec<Transport>>,
    rest_client: Option<Path>,
    grpc_client: Option<Path>,
    ir_fn: Option<Path>,
    rest_binding_fn: Option<Path>,
    grpc_binding_fn: Option<Path>,
    config_key: Option<String>,
    policies: Option<Vec<Expr>>,
    expose: Option<Vec<InboundProtocol>>,
    rest_registrar: Option<Path>,
}

impl Settings {
    /// Apply one `key = value`. `per_contract` is called for keys that name a
    /// single contract, so the top level can refuse them in a list.
    fn apply(
        &mut self,
        kv: &KeyValue,
        per_contract: impl Fn(&Ident) -> syn::Result<()>,
    ) -> syn::Result<()> {
        let key = &kv.key;
        let value = kv.value.clone();
        match key.to_string().as_str() {
            "local" => {
                per_contract(key)?;
                self.local = Some(local_factory(value)?);
            }
            "transports" => self.transports = Some(into_transports(value, key)?),
            "policies" => self.policies = Some(into_exprs(value, key)?),
            "expose" => self.expose = Some(into_inbound(value, key)?),
            name => {
                let path_slot = match name {
                    "rest_client" => Some(&mut self.rest_client),
                    "grpc_client" => Some(&mut self.grpc_client),
                    "ir_fn" => Some(&mut self.ir_fn),
                    "rest_binding_fn" => Some(&mut self.rest_binding_fn),
                    "grpc_binding_fn" => Some(&mut self.grpc_binding_fn),
                    "rest_registrar" => Some(&mut self.rest_registrar),
                    _ => None,
                };
                if let Some(slot) = path_slot {
                    per_contract(key)?;
                    *slot = Some(expr_into_path(value, key)?);
                } else if name == "config_key" {
                    per_contract(key)?;
                    self.config_key = Some(expr_into_string(value, key)?);
                } else {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown #[toolkit::provides] arg `{name}`"),
                    ));
                }
            }
        }
        Ok(())
    }
}

impl Parse for ProvidesDecl {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        Self::parse_anchored(input, &Anchor::CallSite)
    }
}

impl ProvidesDecl {
    /// Parse the arguments; errors about the attribute as a whole go to `anchor`.
    fn parse_anchored(input: ParseStream, anchor: &Anchor) -> syn::Result<Self> {
        let args: ContractArgs = input.parse()?;

        let mut top = Settings::default();
        for kv in &args.rest {
            top.apply(kv, |key| args.check_per_contract_key(key))?;
        }
        args.require_contract(anchor)?;

        let mut contracts = Vec::with_capacity(args.contracts.len());
        for entry in &args.contracts {
            let mut settings = top.clone();
            for kv in &entry.opts {
                settings.apply(kv, |_| Ok(()))?;
            }
            let Settings {
                local,
                transports,
                rest_client,
                grpc_client,
                ir_fn,
                rest_binding_fn,
                grpc_binding_fn,
                config_key,
                policies,
                expose,
                rest_registrar,
            } = settings;
            let expose = expose.unwrap_or_default();
            let transports = transports.unwrap_or_else(|| vec![Transport::Local]);
            match (&local, transports.contains(&Transport::Local)) {
                (None, true) => {
                    return Err(args.error_at(
                        entry,
                        anchor,
                        "missing required arg `local = path::to::factory_fn` or `local = self.method` \
                         (required when `transports` includes `local`)",
                    ));
                }
                (Some(_), false) => {
                    return Err(args.error_at(
                        entry,
                        anchor,
                        "`local = ...` is given but `transports` excludes `local`",
                    ));
                }
                _ => {}
            }
            // Inbound requests are served by the in-process implementation, so
            // an exposed contract cannot do without its factory.
            if !expose.is_empty() && local.is_none() {
                return Err(args.error_at(
                    entry,
                    anchor,
                    "`expose = [rest]` serves the in-process implementation: add \
                     `local = path::to::factory_fn` and keep `local` in `transports`",
                ));
            }
            if let Some(registrar) = &rest_registrar
                && !expose.contains(&InboundProtocol::Rest)
            {
                return Err(syn::Error::new_spanned(
                    registrar,
                    "`rest_registrar` is used only with `expose = [rest]`",
                ));
            }
            contracts.push(ProvidedContract {
                contract: entry.path.clone(),
                local,
                transports,
                rest_client,
                grpc_client,
                ir_fn,
                rest_binding_fn,
                grpc_binding_fn,
                config_key,
                policies,
                expose,
                rest_registrar,
            });
        }
        Ok(Self { contracts })
    }

    /// Read a `#[toolkit::provides(...)]` attribute from source.
    ///
    /// # Errors
    /// The first argument rule the declaration breaks. An error about the
    /// attribute as a whole (no `contract`, a single-form `local` rule) is
    /// located at the attribute.
    pub fn from_attribute(attr: &syn::Attribute) -> syn::Result<Self> {
        let anchor = Anchor::of(attr);
        attr.parse_args_with(|input: ParseStream| Self::parse_anchored(input, &anchor))
    }
}

/// The generated method supplies both arguments. Accept a function path or
/// a method on this gear, without a call or an arbitrary receiver expression.
fn local_factory(value: Expr) -> syn::Result<Expr> {
    match &value {
        Expr::Path(_) => Ok(value),
        Expr::Field(field)
            if matches!(field.member, syn::Member::Named(_))
                && matches!(field.base.as_ref(), Expr::Path(p) if p.path.is_ident("self")) =>
        {
            Ok(value)
        }
        _ => Err(syn::Error::new_spanned(
            value,
            "`local` expects a function path or `self.method`",
        )),
    }
}

fn into_exprs(value: Expr, key: &Ident) -> syn::Result<Vec<Expr>> {
    match value {
        Expr::Array(arr) => Ok(arr.elems.into_iter().collect()),
        other => Err(syn::Error::new_spanned(
            other,
            format!("`{key}` expects `[...]`"),
        )),
    }
}

fn into_inbound(value: Expr, key: &Ident) -> syn::Result<Vec<InboundProtocol>> {
    let mut out = Vec::new();
    for e in into_exprs(value, key)? {
        if !matches!(&e, Expr::Path(p) if p.path.is_ident("rest")) {
            return Err(syn::Error::new_spanned(
                e,
                "`expose` accepts only `rest`; a gRPC service is registered by hand",
            ));
        }
        if out.contains(&InboundProtocol::Rest) {
            return Err(syn::Error::new_spanned(
                e,
                "`rest` is listed more than once",
            ));
        }
        out.push(InboundProtocol::Rest);
    }
    Ok(out)
}

fn into_transports(value: Expr, key: &Ident) -> syn::Result<Vec<Transport>> {
    let exprs = into_exprs(value, key)?;
    let mut out = Vec::with_capacity(exprs.len());
    for e in exprs {
        let Expr::Path(p) = &e else {
            return Err(syn::Error::new_spanned(
                e,
                "transports list expects bare idents: `local`, `rest`, `grpc`",
            ));
        };
        let Some(seg) = p.path.segments.last() else {
            return Err(syn::Error::new_spanned(p, "empty transport name"));
        };
        let name = seg.ident.to_string();
        match name.as_str() {
            "local" => out.push(Transport::Local),
            "rest" => out.push(Transport::Rest),
            "grpc" => out.push(Transport::Grpc),
            other => {
                return Err(syn::Error::new_spanned(
                    &seg.ident,
                    format!("unknown transport `{other}`; expected local | rest | grpc"),
                ));
            }
        }
    }
    Ok(out)
}
