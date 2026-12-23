//! `#[toolkit::gear(...)]`: gear identity, capabilities, lifecycle and GTS
//! publication.
//!
//! ```
//! use toolkit_macro_model::gear::{Capability, GearDecl, StopTimeout};
//!
//! let decl: GearDecl = syn::parse_quote!(
//!     name = "event-broker",
//!     capabilities = [db, rest, stateful],
//!     lifecycle(entry = "serve", stop_timeout = "30s"),
//!     gts_publication(crates = [event_broker_sdk]),
//! );
//! assert_eq!(decl.name, "event-broker");
//! assert_eq!(decl.capabilities, [Capability::Db, Capability::Rest, Capability::Stateful]);
//! let lifecycle = decl.lifecycle.as_ref().unwrap();
//! assert_eq!(lifecycle.entry, "serve");
//! assert!(matches!(lifecycle.stop_timeout, StopTimeout::Fixed(d) if d.to_duration().as_secs() == 30));
//! ```

mod gts_publication;
mod lifecycle;

use crate::anchor::Anchor;

pub use gts_publication::GtsPublication;
pub use lifecycle::{DurationUnit, HumanDuration, Lifecycle, StopTimeout};

use proc_macro2::Span;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Expr, Ident, Lit, Meta, MetaNameValue, Path, Token};

/// A capability listed in `capabilities = [...]`.
///
/// Exhaustive on purpose: a new capability needs a registration in the macro,
/// so a reader that does not know it should fail to compile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    /// `db`: the gear implements `DatabaseCapability`.
    Db,
    /// `rest`: the gear implements `RestApiCapability`.
    Rest,
    /// `rest_host`: the gear implements `ApiGatewayCapability`.
    RestHost,
    /// `stateful`: the gear runs a background task.
    Stateful,
    /// `system`: the gear belongs to the system group.
    System,
    /// `grpc_hub`: the gear implements `GrpcHubCapability`.
    GrpcHub,
    /// `grpc`: the gear implements `GrpcServiceCapability`.
    Grpc,
}

impl Capability {
    /// Every capability spelling, in documentation order.
    pub const VALID: &'static [&'static str] = &[
        "db",
        "rest",
        "rest_host",
        "stateful",
        "system",
        "grpc_hub",
        "grpc",
    ];

    /// The spelling used in `capabilities = [...]`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Capability::Db => "db",
            Capability::Rest => "rest",
            Capability::RestHost => "rest_host",
            Capability::Stateful => "stateful",
            Capability::System => "system",
            Capability::GrpcHub => "grpc_hub",
            Capability::Grpc => "grpc",
        }
    }

    /// The capability spelled `name`, if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "db" => Some(Capability::Db),
            "rest" => Some(Capability::Rest),
            "rest_host" => Some(Capability::RestHost),
            "stateful" => Some(Capability::Stateful),
            "system" => Some(Capability::System),
            "grpc_hub" => Some(Capability::GrpcHub),
            "grpc" => Some(Capability::Grpc),
            _ => None,
        }
    }

    fn suggest_similar(input: &str) -> Vec<&'static str> {
        let mut suggestions: Vec<(&str, f64)> = Self::VALID
            .iter()
            .map(|&cap| (cap, strsim::jaro_winkler(input, cap)))
            .filter(|(_, score)| *score > 0.6) // Only suggest if reasonably similar
            .collect();

        suggestions.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        suggestions
            .into_iter()
            .take(2)
            .map(|(cap, _)| cap)
            .collect()
    }

    /// `name` as a capability, or an error at `at` suggesting similar names.
    fn parse_name(name: &str, at: &dyn quote::ToTokens) -> syn::Result<Self> {
        Self::from_name(name).ok_or_else(|| {
            let suggestions = Self::suggest_similar(name);
            let error_msg = if suggestions.is_empty() {
                format!(
                    "unknown capability '{name}', expected one of: db, rest, rest_host, stateful, system, grpc_hub, grpc"
                )
            } else {
                format!(
                    "unknown capability '{name}'\n       = help: did you mean one of: {}?",
                    suggestions.join(", ")
                )
            };
            syn::Error::new_spanned(at, error_msg)
        })
    }
}

/// Validates that a gear name follows kebab-case naming convention.
///
/// - Must contain only lowercase letters (a-z), digits (0-9), and hyphens (-)
/// - Must start with a lowercase letter
/// - Must not end with a hyphen
/// - Must not contain consecutive hyphens
/// - Must not contain underscores (use hyphens instead)
///
/// Valid: `file-parser`, `api-gateway`, `types-registry`.
/// Invalid: `file_parser` (underscores), `FileParser` (uppercase), `-parser`.
///
/// # Errors
/// The rule the name breaks, as a diagnostic message.
pub fn validate_kebab_case(name: &str) -> Result<(), String> {
    let Some(first_char) = name.chars().next() else {
        return Err("gear name cannot be empty".to_owned());
    };

    // Check for underscores (common mistake)
    if name.contains('_') {
        let suggested = name.replace('_', "-");
        return Err(format!(
            "gear name must use kebab-case, not snake_case\n       = help: use '{suggested}' instead of '{name}'"
        ));
    }

    if !first_char.is_ascii_lowercase() {
        return Err(format!(
            "gear name must start with a lowercase letter, found '{first_char}'"
        ));
    }

    if name.ends_with('-') {
        return Err("gear name must not end with a hyphen".to_owned());
    }

    let mut prev_was_hyphen = false;
    for ch in name.chars() {
        if ch == '-' {
            if prev_was_hyphen {
                return Err("gear name must not contain consecutive hyphens".to_owned());
            }
            prev_was_hyphen = true;
        } else if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            prev_was_hyphen = false;
        } else {
            return Err(format!(
                "gear name must contain only lowercase letters, digits, and hyphens, found '{ch}'"
            ));
        }
    }

    Ok(())
}

/// A parsed `#[toolkit::gear(...)]` declaration.
///
/// [`Parse`] reads the arguments; [`GearDecl::check_item`] applies the rules
/// that need the annotated struct.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GearDecl {
    /// Gear name (`name = "..."`), validated kebab-case.
    pub name: String,
    /// Location of the `name` string literal.
    pub name_span: Span,
    /// Legacy `deps = [...]` crate identifiers, in order.
    pub deps: Vec<Ident>,
    /// Capabilities in declaration order.
    pub capabilities: Vec<Capability>,
    /// Constructor expression (`ctor = ...`); `Default::default()` when absent.
    pub ctor: Option<Expr>,
    /// Client trait path (`client = ...`) checked for object safety.
    pub client: Option<Path>,
    /// `lifecycle(...)` section, with defaults applied.
    pub lifecycle: Option<Lifecycle>,
    /// `gts_publication(...)` section, with defaults applied.
    pub gts_publication: Option<GtsPublication>,
    /// `one_per_installation = true`: at most one instance of this gear may run
    /// in an installation. The macro generates nothing for it; composition
    /// tooling checks it across processes.
    pub one_per_installation: bool,
}

impl GearDecl {
    /// Runtime names of the legacy `deps`: the crate identifier with
    /// underscores replaced by hyphens (`authn_resolver` → `authn-resolver`).
    #[must_use]
    pub fn dep_gear_names(&self) -> Vec<String> {
        self.deps
            .iter()
            .map(|ident| ident.to_string().replace('_', "-"))
            .collect()
    }

    /// Whether the gear declares `capability`.
    #[must_use]
    pub fn has_capability(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// Rules that need the annotated struct: `gts_publication(...)` is refused
    /// on a generic struct and on a `system` gear.
    ///
    /// # Errors
    /// At the generics, or at the attribute for a `system` gear.
    pub fn check_item(&self, generics: &syn::Generics) -> syn::Result<()> {
        self.check_item_at(generics, &Anchor::CallSite)
    }

    fn check_item_at(&self, generics: &syn::Generics, anchor: &Anchor) -> syn::Result<()> {
        if self.gts_publication.is_none() {
            return Ok(());
        }
        if !generics.params.is_empty() {
            return Err(syn::Error::new_spanned(
                generics,
                "`gts_publication(...)` is not supported on a generic gear struct",
            ));
        }
        if self.has_capability(Capability::System) {
            return Err(anchor.error(
                "`gts_publication(...)` is not supported on a `system` gear: the system group \
                 initializes before the GTS barrier",
            ));
        }
        Ok(())
    }

    /// Read a `#[toolkit::gear(...)]` attribute of an item with `generics`.
    ///
    /// # Errors
    /// The first argument or item rule the declaration breaks. Errors that the
    /// macro reports at its call site (no `name`, lifecycle rules, a `system`
    /// gear publishing GTS) are located at the attribute.
    pub fn from_attribute(attr: &syn::Attribute, generics: &syn::Generics) -> syn::Result<Self> {
        let anchor = Anchor::of(attr);
        let decl =
            attr.parse_args_with(|input: ParseStream| Self::parse_anchored(input, &anchor))?;
        decl.check_item_at(generics, &anchor)?;
        Ok(decl)
    }
}

/// Whether `attr` is `#[toolkit::gear(...)]` or `#[gear(...)]`.
#[must_use]
pub fn is_gear_attribute(attr: &syn::Attribute) -> bool {
    let path = attr.path();
    path.segments.last().is_some_and(|s| s.ident == "gear")
        && (path.segments.len() == 1 || path.segments.first().is_some_and(|s| s.ident == "toolkit"))
}

/// Settings collected while reading the arguments.
#[derive(Default)]
struct Builder {
    name: Option<(String, Span)>,
    deps: Option<Vec<Ident>>,
    capabilities: Option<Vec<Capability>>,
    ctor: Option<Expr>,
    client: Option<Path>,
    lifecycle: Option<Lifecycle>,
    gts_publication: Option<GtsPublication>,
    one_per_installation: Option<bool>,
}

fn duplicate(path: &Path, key: &str) -> syn::Error {
    syn::Error::new_spanned(path, format!("duplicate `{key}` parameter"))
}

impl Builder {
    fn name(&mut self, nv: MetaNameValue) -> syn::Result<()> {
        if self.name.is_some() {
            return Err(duplicate(&nv.path, "name"));
        }
        match nv.value {
            Expr::Lit(syn::ExprLit {
                lit: Lit::Str(s), ..
            }) => {
                let gear_name = s.value();
                if let Err(err) = validate_kebab_case(&gear_name) {
                    return Err(syn::Error::new_spanned(s, err));
                }
                self.name = Some((gear_name, s.span()));
                Ok(())
            }
            other => Err(syn::Error::new_spanned(
                other,
                "name must be a string literal, e.g. name = \"my-gear\"",
            )),
        }
    }

    fn ctor(&mut self, nv: MetaNameValue) -> syn::Result<()> {
        if self.ctor.is_some() {
            return Err(duplicate(&nv.path, "ctor"));
        }
        if let Expr::Lit(syn::ExprLit {
            lit: Lit::Str(s), ..
        }) = &nv.value
        {
            return Err(syn::Error::new_spanned(
                s,
                "ctor must be a Rust expression, not a string literal. \
                 Use: ctor = MyType::new()  (with parentheses), \
                 or:  ctor = Default::default()",
            ));
        }
        self.ctor = Some(nv.value);
        Ok(())
    }

    fn client(&mut self, nv: MetaNameValue) -> syn::Result<()> {
        if self.client.is_some() {
            return Err(duplicate(&nv.path, "client"));
        }
        match nv.value {
            Expr::Path(ep) => {
                self.client = Some(ep.path);
                Ok(())
            }
            other => Err(syn::Error::new_spanned(
                other,
                "client must be a trait path, e.g. client = crate::api::MyClient",
            )),
        }
    }

    fn one_per_installation(&mut self, nv: MetaNameValue) -> syn::Result<()> {
        if self.one_per_installation.is_some() {
            return Err(duplicate(&nv.path, "one_per_installation"));
        }
        match nv.value {
            Expr::Lit(syn::ExprLit {
                lit: Lit::Bool(b), ..
            }) => {
                self.one_per_installation = Some(b.value);
                Ok(())
            }
            other => Err(syn::Error::new_spanned(
                other,
                "one_per_installation must be a bool, e.g. one_per_installation = true",
            )),
        }
    }

    fn deps(&mut self, nv: MetaNameValue) -> syn::Result<()> {
        const HINT: &str =
            "deps must be crate identifiers, e.g. deps = [authn_resolver, types_registry]";
        if self.deps.is_some() {
            return Err(duplicate(&nv.path, "deps"));
        }
        let Expr::Array(arr) = nv.value else {
            return Err(syn::Error::new_spanned(
                nv.value,
                "deps must be an array, e.g. deps = [authn_resolver, types_registry]",
            ));
        };
        let mut deps = Vec::with_capacity(arr.elems.len());
        for elem in arr.elems {
            match elem {
                Expr::Path(ref path) => match path.path.get_ident() {
                    Some(ident) => deps.push(ident.clone()),
                    None => return Err(syn::Error::new_spanned(path, HINT)),
                },
                other => return Err(syn::Error::new_spanned(other, HINT)),
            }
        }
        self.deps = Some(deps);
        Ok(())
    }

    fn capabilities(&mut self, nv: MetaNameValue) -> syn::Result<()> {
        if self.capabilities.is_some() {
            return Err(duplicate(&nv.path, "capabilities"));
        }
        let Expr::Array(arr) = nv.value else {
            return Err(syn::Error::new_spanned(
                nv.value,
                "capabilities must be an array, e.g. capabilities = [db, rest]",
            ));
        };
        let mut caps = Vec::with_capacity(arr.elems.len());
        for elem in arr.elems {
            match elem {
                Expr::Path(ref path) => {
                    let Some(ident) = path.path.get_ident() else {
                        return Err(syn::Error::new_spanned(
                            path,
                            "capability must be a simple identifier (db, rest, rest_host, stateful)",
                        ));
                    };
                    caps.push(Capability::parse_name(&ident.to_string(), ident)?);
                }
                Expr::Lit(syn::ExprLit {
                    lit: Lit::Str(s), ..
                }) => caps.push(Capability::parse_name(&s.value(), &s)?),
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "capability must be an identifier or string literal (\"db\", \"rest\", \"rest_host\", \"stateful\")",
                    ));
                }
            }
        }
        self.capabilities = Some(caps);
        Ok(())
    }

    fn build(self, anchor: &Anchor) -> syn::Result<GearDecl> {
        let (name, name_span) = self.name.ok_or_else(|| {
            anchor.error("name parameter is required, e.g. #[gear(name = \"my-gear\", ...)]")
        })?;
        Ok(GearDecl {
            name,
            name_span,
            deps: self.deps.unwrap_or_default(),
            capabilities: self.capabilities.unwrap_or_default(),
            ctor: self.ctor,
            client: self.client,
            lifecycle: self.lifecycle,
            gts_publication: self.gts_publication,
            one_per_installation: self.one_per_installation.unwrap_or(false),
        })
    }
}

fn path_last_is(path: &Path, want: &str) -> bool {
    path.segments.last().is_some_and(|s| s.ident == want)
}

impl Parse for GearDecl {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        Self::parse_anchored(input, &Anchor::CallSite)
    }
}

impl GearDecl {
    /// Parse the arguments; errors about the attribute as a whole go to `anchor`.
    fn parse_anchored(input: ParseStream, anchor: &Anchor) -> syn::Result<Self> {
        let mut b = Builder::default();
        let punctuated: Punctuated<Meta, Token![,]> =
            input.parse_terminated(Meta::parse, Token![,])?;

        for meta in punctuated {
            match meta {
                Meta::NameValue(nv) if nv.path.is_ident("name") => b.name(nv)?,
                Meta::NameValue(nv) if nv.path.is_ident("ctor") => b.ctor(nv)?,
                Meta::NameValue(nv) if nv.path.is_ident("client") => b.client(nv)?,
                Meta::NameValue(nv) if nv.path.is_ident("one_per_installation") => {
                    b.one_per_installation(nv)?;
                }
                Meta::NameValue(nv) if nv.path.is_ident("deps") => b.deps(nv)?,
                Meta::NameValue(nv) if nv.path.is_ident("capabilities") => b.capabilities(nv)?,
                // Accept `lifecycle(...)` and also namespaced like `toolkit::gear::lifecycle(...)`
                Meta::List(list) if path_last_is(&list.path, "lifecycle") => {
                    if b.lifecycle.is_some() {
                        return Err(syn::Error::new_spanned(
                            list.path,
                            "duplicate `lifecycle(...)` parameter",
                        ));
                    }
                    b.lifecycle = Some(lifecycle::parse_section(&list, anchor)?);
                }
                Meta::List(list) if list.path.is_ident("gts_publication") => {
                    if b.gts_publication.is_some() {
                        return Err(syn::Error::new_spanned(
                            list.path,
                            "duplicate `gts_publication(...)` parameter",
                        ));
                    }
                    b.gts_publication = Some(gts_publication::parse(&list)?);
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "unknown attribute parameter",
                    ));
                }
            }
        }
        b.build(anchor)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
