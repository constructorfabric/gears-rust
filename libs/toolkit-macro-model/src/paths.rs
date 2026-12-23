//! Path helpers behind the naming rules of generated SDK items.

use syn::punctuated::Punctuated;
use syn::{Ident, Path, PathArguments, PathSegment, Token};

/// The last segment of a contract path: the trait name.
pub fn contract_ident(path: &Path) -> syn::Result<Ident> {
    path.segments
        .last()
        .map(|s| s.ident.clone())
        .ok_or_else(|| syn::Error::new_spanned(path, "`contract` path is empty"))
}

/// Take all segments of `path` except the last (the trait name itself):
/// `foo::bar::Baz` → `foo::bar`. A single-segment path yields an empty path so
/// a subsequent [`append_segment`] resolves against the call-site scope.
pub fn parent_module(path: &Path) -> syn::Result<Path> {
    if path.segments.is_empty() {
        return Err(syn::Error::new_spanned(path, "contract path is empty"));
    }
    let mut segments: Punctuated<PathSegment, Token![::]> = Punctuated::new();
    let n = path.segments.len();
    for (i, seg) in path.segments.iter().enumerate() {
        if i + 1 < n {
            segments.push(seg.clone());
        }
    }
    Ok(Path {
        leading_colon: path.leading_colon,
        segments,
    })
}

/// `parent` + `ident` → `parent::ident`. An empty parent yields a bare-ident
/// path resolved against the call-site scope.
pub fn append_segment(parent: &Path, ident: &Ident) -> Path {
    let mut out = parent.clone();
    out.segments.push(PathSegment {
        ident: ident.clone(),
        arguments: PathArguments::None,
    });
    out
}

/// A sibling of the contract trait: `sdk::PaymentApi` + `PaymentApiRestClient`
/// → `sdk::PaymentApiRestClient`.
///
/// Callers build `ident` the way the macros always have: a name derived from
/// the trait ident keeps that ident's span, so a missing SDK item is reported
/// at the contract path in the attribute.
pub fn sibling(contract: &Path, ident: &Ident) -> syn::Result<Path> {
    Ok(append_segment(&parent_module(contract)?, ident))
}
