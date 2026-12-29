//! Contract identity (`#[toolkit::contract]`), providers and consumers.
//!
//! ```
//! use toolkit_macro_model::contract::{ContractDecl, ContractKind};
//!
//! let item: syn::ItemTrait = syn::parse_quote!(pub trait PaymentApiV2 {});
//! let decl = ContractDecl::new(syn::parse_quote!(gear = "payments", version = "v2"), &item).unwrap();
//! assert_eq!(decl.kind, ContractKind::Api);
//! assert_eq!(decl.version, "v2");
//!
//! let err = ContractDecl::new(syn::parse_quote!(gear = "payments", version = "v1"), &item).unwrap_err();
//! assert!(err.to_string().contains("trait name declares major version `v2`"));
//! ```

pub mod consumes;
pub mod provides;

use syn::ItemTrait;

/// Arguments of `#[toolkit::contract(gear = "...", version = "...", rest(...))]`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContractAttr {
    /// Owning gear name the contract belongs to.
    pub gear: String,
    /// Contract version string (the major version is also encoded in versioned trait names).
    pub version: String,
    /// `rest(...)`: the contract also declares its REST projection
    /// `<Trait>Rest`, with these projection arguments.
    pub rest: Option<ProjectionArgs>,
}

/// Unparsed arguments of a projection declared inside `#[toolkit::contract]`.
/// The projection macro owns their grammar.
#[derive(Debug, Clone)]
pub struct ProjectionArgs(pub proc_macro2::TokenStream);

/// Compares the source text, not the spans.
impl PartialEq for ProjectionArgs {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_string() == other.0.to_string()
    }
}

impl Eq for ProjectionArgs {}

mod kw {
    syn::custom_keyword!(gear);
    syn::custom_keyword!(version);
    syn::custom_keyword!(rest);
}

impl syn::parse::Parse for ContractAttr {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut gear: Option<String> = None;
        let mut version: Option<String> = None;
        let mut rest: Option<ProjectionArgs> = None;

        while !input.is_empty() {
            let lookahead = input.lookahead1();
            if lookahead.peek(kw::gear) {
                let _kw = input.parse::<kw::gear>()?;
                let _eq = input.parse::<syn::Token![=]>()?;
                let lit = input.parse::<syn::LitStr>()?;
                if gear.is_some() {
                    return Err(syn::Error::new(lit.span(), "duplicate `gear` parameter"));
                }
                gear = Some(lit.value());
            } else if lookahead.peek(kw::version) {
                let _kw = input.parse::<kw::version>()?;
                let _eq = input.parse::<syn::Token![=]>()?;
                let lit = input.parse::<syn::LitStr>()?;
                if version.is_some() {
                    return Err(syn::Error::new(lit.span(), "duplicate `version` parameter"));
                }
                version = Some(lit.value());
            } else if lookahead.peek(kw::rest) {
                let key = input.parse::<kw::rest>()?;
                let content;
                syn::parenthesized!(content in input);
                if rest.is_some() {
                    return Err(syn::Error::new(key.span, "duplicate `rest(...)` parameter"));
                }
                rest = Some(ProjectionArgs(content.parse()?));
            } else {
                return Err(lookahead.error());
            }

            if input.peek(syn::Token![,]) {
                let _comma = input.parse::<syn::Token![,]>()?;
            }
        }

        let gear =
            gear.ok_or_else(|| input.error("missing required `gear = \"...\"` parameter"))?;
        let version =
            version.ok_or_else(|| input.error("missing required `version = \"...\"` parameter"))?;

        Ok(Self {
            gear,
            version,
            rest,
        })
    }
}

/// Contract type, encoded in the trait-name suffix (PRD #1536 D6). Mirrors
/// `toolkit_contract::descriptor::ContractKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContractKind {
    /// Trait name ends in `Api`: a public cross-gear API.
    Api,
    /// Trait name ends in `Embedded`: an in-process-only contract.
    Embedded,
    /// Trait name ends in `Backend`: a pluggable backend contract.
    Backend,
    /// Trait name ends in `Extension`: an extension-point contract.
    Extension,
}

impl ContractKind {
    /// Match a trait-name suffix to a [`ContractKind`].
    ///
    /// A trailing major-version marker is ignored, so `PaymentApiV2` classifies
    /// as [`ContractKind::Api`] exactly like `PaymentApi` (ADR-0007: parallel
    /// versioned traits). See [`strip_version_suffix`].
    #[must_use]
    pub fn from_suffix(name: &str) -> Option<Self> {
        let name = strip_version_suffix(name);
        if name.ends_with("Api") {
            Some(ContractKind::Api)
        } else if name.ends_with("Embedded") {
            Some(ContractKind::Embedded)
        } else if name.ends_with("Backend") {
            Some(ContractKind::Backend)
        } else if name.ends_with("Extension") {
            Some(ContractKind::Extension)
        } else {
            None
        }
    }

    /// Whether this kind permits a transport projection (`*Rest`, `*Grpc`).
    #[must_use]
    pub const fn is_remote_capable(self) -> bool {
        matches!(self, ContractKind::Api | ContractKind::Backend)
    }

    /// The contract-type suffix this kind corresponds to, for diagnostics.
    #[must_use]
    pub const fn suffix(self) -> &'static str {
        match self {
            ContractKind::Api => "Api",
            ContractKind::Embedded => "Embedded",
            ContractKind::Backend => "Backend",
            ContractKind::Extension => "Extension",
        }
    }
}

/// Strip a trailing major-version marker (`V` + digits) from a trait name, so
/// the contract-type suffix rule classifies the *type*, not the version.
///
/// Only a real `V<digits>` tail is removed, and never the whole name, so the
/// rule stays strict: `PaymentServiceV2` → `PaymentService`, which still has no
/// contract-type suffix and is still rejected.
///
/// ```text
/// PaymentApiV2  → PaymentApi     PaymentApi → PaymentApi (unchanged)
/// PaymentApiV10 → PaymentApi     V2         → V2         (nothing to classify)
/// Api2          → Api2           PaymentApiV → PaymentApiV
/// ```
#[must_use]
pub fn strip_version_suffix(name: &str) -> &str {
    let without_digits = name.trim_end_matches(|c: char| c.is_ascii_digit());
    // Require: digits were actually present, they are preceded by `V`, and
    // something remains in front of that `V` to classify.
    if without_digits.len() < name.len()
        && without_digits.len() > 1
        && without_digits.ends_with('V')
    {
        // `V` is ASCII, so trimming one byte is a valid char boundary.
        &without_digits[..without_digits.len() - 1]
    } else {
        name
    }
}

/// The trailing major-version marker of a trait name, lowercased so it can be
/// compared directly against the `version = "vN"` attribute spelling:
/// `PaymentApiV2` → `Some("v2")`, `PaymentApi` → `None`.
#[must_use]
pub fn version_marker(name: &str) -> Option<String> {
    let stripped = strip_version_suffix(name);
    if stripped.len() == name.len() {
        None
    } else {
        Some(name[stripped.len()..].to_ascii_lowercase())
    }
}

/// Identity of a `#[toolkit::contract]` trait: owner, version, name and kind.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContractDecl {
    /// Owning gear name.
    pub gear: String,
    /// Declared version.
    pub version: String,
    /// The trait identifier.
    pub trait_name: syn::Ident,
    /// Contract kind derived from the trait-name suffix.
    pub kind: ContractKind,
}

impl ContractDecl {
    /// Check the attribute against the annotated trait.
    ///
    /// The trait name must end in a contract-type suffix, optionally followed
    /// by a major-version marker that agrees with `version`. An unmarked name
    /// (`PaymentApi` with `version = "v1"`) is unconstrained.
    ///
    /// # Errors
    /// At the trait name.
    pub fn new(attr: ContractAttr, item: &ItemTrait) -> syn::Result<Self> {
        let trait_name = item.ident.to_string();
        let kind = ContractKind::from_suffix(&trait_name).ok_or_else(|| {
            syn::Error::new(
                item.ident.span(),
                "contract trait name must end with one of: `Api`, `Embedded`, `Backend`, `Extension` \
                 (PRD #1536 D6: contract type encoded in trait-name suffix)",
            )
        })?;

        // A marker that disagrees with `version` would make the name a reader
        // trusts and the descriptor a consumer resolves claim different major
        // versions.
        if let Some(marker) = version_marker(&trait_name)
            && marker != attr.version
        {
            return Err(syn::Error::new(
                item.ident.span(),
                format!(
                    "trait name declares major version `{marker}` but the contract declares \
                     `version = \"{}\"`; they must agree (ADR-0007: the trait-name marker, \
                     `version`, and the projection `base_path` all spell the same version)",
                    attr.version
                ),
            ));
        }

        Ok(Self {
            gear: attr.gear,
            version: attr.version,
            trait_name: item.ident.clone(),
            kind,
        })
    }

    /// Read a `#[toolkit::contract(...)]` attribute of `item`.
    ///
    /// # Errors
    /// The first argument or naming rule the declaration breaks.
    pub fn from_attribute(attr: &syn::Attribute, item: &ItemTrait) -> syn::Result<Self> {
        Self::new(attr.parse_args()?, item)
    }
}

/// Whether `attr` is the `ToolKit` attribute `name`: `#[name]`,
/// `#[toolkit::name]` or `#[toolkit_contract::name]`.
#[must_use]
pub fn is_contract_attribute(attr: &syn::Attribute, name: &str) -> bool {
    let path = attr.path();
    path.segments.last().is_some_and(|s| s.ident == name)
        && (path.segments.len() == 1
            || path
                .segments
                .first()
                .is_some_and(|s| s.ident == "toolkit" || s.ident == "toolkit_contract"))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
