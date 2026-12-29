//! Where an error that belongs to no single argument is reported.
//!
//! Inside a proc macro that is the call site, which the compiler shows as the
//! whole attribute; the macros' diagnostics depend on it. A source tool parses
//! with `syn::parse_file`, where the call site has no location, so the
//! `from_attribute` readers anchor these errors at the attribute's tokens.

use proc_macro2::{Span, TokenStream};
use quote::ToTokens;

/// Location for errors about the attribute as a whole.
pub enum Anchor {
    /// The macro call site (the proc-macro path).
    CallSite,
    /// The tokens of the attribute being read from source.
    Tokens(TokenStream),
}

impl Anchor {
    /// Anchor at `attr`.
    pub fn of(attr: &syn::Attribute) -> Self {
        Self::Tokens(attr.to_token_stream())
    }

    /// An error about the attribute as a whole.
    pub fn error(&self, msg: impl std::fmt::Display) -> syn::Error {
        match self {
            Self::CallSite => syn::Error::new(Span::call_site(), msg),
            Self::Tokens(tokens) => syn::Error::new_spanned(tokens, msg),
        }
    }
}
