//! `gts_publication(...)` of `#[toolkit::gear]`.
//!
//! ```text
//! gts_publication(
//!     crates = [crate, my_gear_sdk],          // crate-local collectors
//!     entities = Self::configured_entities,   // optional, config-only
//!     publisher = path::to::adapter,          // optional
//! )
//! ```
//!
//! The publisher adapter defaults to `::types_registry_sdk::publication`.

use syn::{Expr, MetaList, Path};

/// A parsed `gts_publication(...)` section, with the default publisher applied.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GtsPublication {
    /// Crates whose `gts_declarations()` collectors are published, in order.
    pub crates: Vec<Path>,
    /// Publisher adapter module (`publisher = ...`, default
    /// `::types_registry_sdk::publication`).
    pub publisher: Path,
    /// Whether `publisher` was written explicitly.
    pub publisher_explicit: bool,
    /// Function returning configured entities (`entities = ...`).
    pub entities: Option<Path>,
}

fn expect_path(expr: Expr, what: &str) -> syn::Result<Path> {
    match expr {
        Expr::Path(p) => Ok(p.path),
        other => Err(syn::Error::new_spanned(
            other,
            format!("`{what}` must be a path"),
        )),
    }
}

/// Parse the `gts_publication(...)` list.
///
/// # Errors
/// An unknown, removed or duplicate argument, a value that is not a path or a
/// list of paths, a crate listed twice, or neither `crates` nor `entities`.
pub(super) fn parse(list: &MetaList) -> syn::Result<GtsPublication> {
    let mut crates: Option<Vec<Path>> = None;
    let mut publisher: Option<Path> = None;
    let mut entities: Option<Path> = None;

    list.parse_nested_meta(|meta| {
        let key = meta
            .path
            .get_ident()
            .map(ToString::to_string)
            .unwrap_or_default();
        let duplicate = |seen: bool| -> syn::Result<()> {
            if seen {
                Err(meta.error(format!("duplicate `{key}` in `gts_publication(...)`")))
            } else {
                Ok(())
            }
        };
        match key.as_str() {
            "crates" => {
                duplicate(crates.is_some())?;
                let Expr::Array(array) = meta.value()?.parse::<Expr>()? else {
                    return Err(
                        meta.error("`crates` must be a list, e.g. crates = [crate, my_sdk]")
                    );
                };
                let mut paths = Vec::new();
                for elem in array.elems {
                    let path = expect_path(elem, "crates")?;
                    if paths.contains(&path) {
                        return Err(syn::Error::new_spanned(
                            path,
                            "crate listed twice in `crates`",
                        ));
                    }
                    paths.push(path);
                }
                crates = Some(paths);
            }
            "publisher" => {
                duplicate(publisher.is_some())?;
                publisher = Some(expect_path(meta.value()?.parse()?, "publisher")?);
            }
            "entities" => {
                duplicate(entities.is_some())?;
                entities = Some(expect_path(meta.value()?.parse()?, "entities")?);
            }
            "on_admitted" => {
                return Err(meta.error(
                    "`on_admitted` is removed: the runtime admits the manifest before `init`; \
                     bind plugin clients in `init` from `GearCtx::gts_publication_manifest()`",
                ));
            }
            _ => {
                return Err(meta
                    .error("unknown `gts_publication(...)` argument; expected crates, publisher or entities"));
            }
        }
        Ok(())
    })?;

    let publisher_explicit = publisher.is_some();
    let publisher =
        publisher.unwrap_or_else(|| syn::parse_quote!(::types_registry_sdk::publication));
    let crates = crates.unwrap_or_default();
    if crates.is_empty() && entities.is_none() {
        return Err(syn::Error::new_spanned(
            &list.path,
            "`gts_publication(...)` publishes nothing: give `crates = [...]`, `entities = ...` or both",
        ));
    }
    Ok(GtsPublication {
        crates,
        publisher,
        publisher_explicit,
        entities,
    })
}
