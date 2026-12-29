//! The declaration read service.
//!
//! Owns the two things a handler must not be trusted to remember: that the
//! visibility predicate travels into the query rather than filtering a page
//! afterwards, and that a gated single read answers *absent* rather than
//! *forbidden*.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use toolkit_db::secure::DBRunner;
use toolkit_macros::domain_model;
use toolkit_odata::ODataQuery;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::{Declaration, DeclarationRepository};
use crate::domain::category::visibility;
use crate::domain::error::DomainError;
use crate::domain::odata::Listing;
use crate::domain::validation::{TypeReader, TypeValidator};

/// A declaration together with the trait set a client renders it by.
#[domain_model]
#[derive(Debug, Clone)]
pub struct RenderedDeclaration {
    /// The declaration itself.
    pub declaration: Declaration,
    /// The value type's effective traits, merged across its inheritance chain.
    ///
    /// Always a JSON object. It is empty in two cases: the type declares no
    /// traits, and the registry holds no such type any more — the declaration
    /// is real and its key and value type are already known, so the read is not
    /// refused over a type that is gone. A registry that could not answer is
    /// neither: the read fails, since an empty object would say the type has no
    /// traits.
    pub traits: Value,
}

/// Reads the traits a client renders a value of a type by.
#[async_trait]
pub trait TypeTraits: Send + Sync {
    /// The effective traits of each of `type_ids`, asked for in one lookup:
    /// every id is a key of the answer, with `None` for one no type is
    /// registered under. A type that declares no traits answers with what the
    /// registry holds for it — `null` or an empty object — not with `None`.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the registry cannot answer;
    /// [`DomainError::Unauthenticated`] or [`DomainError::Unauthorized`] when it
    /// refuses the caller. A failed lookup is never an answer without traits.
    async fn effective_traits(
        &self,
        reader: TypeReader<'_>,
        type_ids: &[String],
    ) -> Result<HashMap<String, Option<Value>>, DomainError>;
}

/// Pair a declaration with its type's traits, defaulting to an empty object
/// for a type that has no entry: one without traits, or one the registry does
/// not hold.
fn pair(declaration: Declaration, traits: &HashMap<String, Value>) -> RenderedDeclaration {
    let traits = traits
        .get(&declaration.value_type_id)
        .cloned()
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    RenderedDeclaration {
        declaration,
        traits,
    }
}

/// Reads over the declaration catalogue.
#[domain_model]
pub struct DeclarationService<R: DeclarationRepository> {
    repo: R,
    types: Arc<dyn TypeTraits>,
    validator: Option<Arc<dyn TypeValidator>>,
}

/// Whether `value_type_id` is the key of a setting declared by its own
/// published type: such a declaration names its own key as its value type.
fn is_published_setting_type(value_type_id: &str) -> bool {
    settings_service_sdk::SettingKey::parse(value_type_id)
        .is_ok_and(|key| key.is_declared_by_type())
}

impl<R: DeclarationRepository> DeclarationService<R> {
    /// Build the service over a repository and the source of type traits.
    pub fn new(repo: R, types: Arc<dyn TypeTraits>) -> Self {
        Self {
            repo,
            types,
            validator: None,
        }
    }

    /// Read the traits of a setting declared by its own published type
    /// through `validator`, which knows where such a type is held. Without
    /// it those declarations render with no traits.
    #[must_use]
    pub fn with_validator(mut self, validator: Arc<dyn TypeValidator>) -> Self {
        self.validator = Some(validator);
        self
    }

    /// Resolve the effective trait set for each distinct value type in one call.
    ///
    /// Batched deliberately: a page of fifty declarations drawn from three value
    /// types is one lookup of three, not fifty.
    ///
    /// Only a type that has traits gets an entry. One that declares none may
    /// answer `null`, not an empty object; kept, that `null` would be served as
    /// the declaration's `traits`. A type the registry does not hold gets no
    /// entry either. A lookup that failed is an error of the whole read.
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-8
    async fn traits_for(
        &self,
        reader: TypeReader<'_>,
        declarations: &[Declaration],
    ) -> Result<HashMap<String, Value>, DomainError> {
        let mut wanted: Vec<String> = declarations
            .iter()
            .map(|d| d.value_type_id.clone())
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        // A setting declared by its own published type is its own value type,
        // and its traits are read where that type is held. A type that is not
        // held there costs the one declaration its traits, as an unknown value
        // type does.
        let (published, wanted): (Vec<String>, Vec<String>) = wanted
            .into_iter()
            .partition(|id| is_published_setting_type(id));
        let mut resolved = HashMap::new();
        if let Some(validator) = self.validator.as_ref() {
            for id in published {
                match validator.resolve_traits(reader, &id).await {
                    Ok(traits) if traits.raw.is_object() => {
                        resolved.insert(id, traits.raw);
                    }
                    Ok(_) | Err(DomainError::Validation { .. }) => {}
                    Err(err) => return Err(err),
                }
            }
        }
        if !wanted.is_empty() {
            resolved.extend(
                self.types
                    .effective_traits(reader, &wanted)
                    .await?
                    .into_iter()
                    .filter_map(|(id, traits)| Some((id, traits?)))
                    .filter(|(_, traits)| traits.is_object()),
            );
        }
        Ok(resolved)
    }
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-8

    /// Attach traits to a resolved set of declarations.
    async fn render(
        &self,
        reader: TypeReader<'_>,
        declarations: Vec<Declaration>,
    ) -> Result<Vec<RenderedDeclaration>, DomainError> {
        let traits = self.traits_for(reader, &declarations).await?;
        Ok(declarations
            .into_iter()
            .map(|declaration| pair(declaration, &traits))
            .collect())
    }

    /// One declaration with its value type's resolved traits, for a response.
    ///
    /// Separate from [`Self::render`] rather than a one-element call into it:
    /// taking the single element back out of a vector would be an unwrap that
    /// only the shape of this function proves safe.
    ///
    /// A mutation renders its answer before it commits: once the change is
    /// durable, a registry that cannot answer must not turn it into an error.
    ///
    /// # Errors
    /// As [`TypeTraits::effective_traits`].
    pub async fn render_one(
        &self,
        reader: TypeReader<'_>,
        declaration: Declaration,
    ) -> Result<RenderedDeclaration, DomainError> {
        let traits = self
            .traits_for(reader, std::slice::from_ref(&declaration))
            .await?;
        Ok(pair(declaration, &traits))
    }

    /// Fetch one declaration, or report it absent.
    ///
    /// # Errors
    /// [`DomainError::NotFound`] when no such declaration exists **or** it falls
    /// outside the caller's administrative domain. The two are one answer by
    /// design: a distinct denial would confirm that a declaration the caller may
    /// not see exists. A failure to read the traits, as [`Self::render_one`].
    pub async fn get<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<RenderedDeclaration, DomainError> {
        let visible = visibility::domain_visibility(scope);
        let found =
            self.repo
                .find(conn, scope, &visible, id)
                .await?
                .ok_or(DomainError::NotFound {
                    resource: "declaration",
                })?;
        self.render_one(reader, found).await
    }

    /// List declarations for the caller.
    ///
    /// # Errors
    /// [`DomainError::Validation`] when the query names an unmapped field, uses
    /// an unsupported operator, requests an unsupported option, or carries an
    /// undecodable cursor. A failure to read the traits, as
    /// [`Self::render_one`]: the page is not served as if its types had none.
    pub async fn list<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        scope: &AccessScope,
        query: &ODataQuery,
    ) -> Result<Listing<RenderedDeclaration>, DomainError> {
        crate::domain::odata::reject_unsupported_options(query, "declarations")?;
        crate::domain::odata::reject_unsortable::<crate::domain::odata::DeclarationOrderField>(
            query,
            "declarations",
        )?;
        let visible = visibility::domain_visibility(scope);
        // The declaration surface is the platform administrator's; no tenant
        // restriction hides a declaration from it, only the domain visibility.
        let page = self
            .repo
            .list(conn, scope, &visible, &[], None, query)
            .await?;
        Ok(Listing {
            items: self.render(reader, page.items).await?,
            page_info: page.page_info,
            total_count: page.total_count,
        })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
