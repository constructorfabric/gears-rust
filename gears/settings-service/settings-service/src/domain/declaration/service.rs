//! The declaration read service.
//!
//! Owns the two things a handler must not be trusted to remember: that the
//! visibility predicate travels into the query rather than filtering a page
//! afterwards, and that a gated single read answers *absent* rather than
//! *forbidden*.

use std::collections::HashMap;
use std::sync::Arc;
use toolkit_macros::domain_model;

use serde_json::Value;
use toolkit_db::secure::DBRunner;
use toolkit_odata::ODataQuery;
use toolkit_security::AccessScope;
use types_registry_sdk::TypesRegistryClient;
use uuid::Uuid;

use super::{Declaration, DeclarationRepository};
use crate::domain::category::visibility;
use crate::domain::error::DomainError;
use crate::domain::odata::Listing;
use crate::domain::validation::TypeValidator;

/// A declaration together with the trait set a client renders it by.
#[domain_model]
#[derive(Debug, Clone)]
pub struct RenderedDeclaration {
    /// The declaration itself.
    pub declaration: Declaration,
    /// The value type's effective traits, merged across its inheritance chain.
    ///
    /// Always a JSON object. It is empty in two cases: the type declares no
    /// traits (the registry's merge answers `null` for such a type, which is
    /// normalized here), and the registry could not answer for this type. A
    /// read is not failed over the second: the declaration is real and its key
    /// and value type are already known, and refusing the whole page because a
    /// rendering hint is unavailable would make the catalogue unreadable
    /// whenever the registry is slow.
    pub traits: Value,
}

/// Pair a declaration with its type's traits, defaulting to an empty object
/// for a type that has no entry: one without traits, or one the registry
/// could not answer for.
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
    types: Arc<dyn TypesRegistryClient>,
    validator: Option<Arc<dyn TypeValidator>>,
}

/// Whether `value_type_id` is the key of a setting declared by its own
/// published type: such a declaration names its own key as its value type.
fn is_published_setting_type(value_type_id: &str) -> bool {
    settings_service_sdk::SettingKey::parse(value_type_id)
        .is_ok_and(|key| key.is_declared_by_type())
}

impl<R: DeclarationRepository> DeclarationService<R> {
    /// Build the service over a repository and the GTS types registry.
    pub fn new(repo: R, types: Arc<dyn TypesRegistryClient>) -> Self {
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
    /// types is three lookups, not fifty. `get_type_schemas` collapses
    /// duplicates and reports per-item failures, so one unknown type costs its
    /// own traits and nothing else.
    ///
    /// Only a type that has traits gets an entry. `effective_traits()` answers
    /// `null`, not an empty object, for a type that declares none; kept, that
    /// `null` would be served as the declaration's `traits`.
    // @cpt-begin:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-8
    async fn traits_for(&self, declarations: &[Declaration]) -> HashMap<String, Value> {
        let mut wanted: Vec<String> = declarations
            .iter()
            .map(|d| d.value_type_id.clone())
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        if wanted.is_empty() {
            return HashMap::new();
        }
        // A setting declared by its own published type is its own value type,
        // and its traits are read where that type is held. A failed read costs
        // the one declaration its traits, as an unknown value type does.
        let (published, wanted): (Vec<String>, Vec<String>) = wanted
            .into_iter()
            .partition(|id| is_published_setting_type(id));
        let mut resolved = HashMap::new();
        if let Some(validator) = self.validator.as_ref() {
            for id in published {
                if let Ok(traits) = validator.resolve_traits(&id).await
                    && traits.raw.is_object()
                {
                    resolved.insert(id, traits.raw);
                }
            }
        }
        if wanted.is_empty() {
            return resolved;
        }

        resolved.extend(
            self.types
                .get_type_schemas(wanted)
                .await
                .into_iter()
                .filter_map(|(id, schema)| {
                    let traits = schema.ok()?.effective_traits();
                    traits.is_object().then_some((id, traits))
                }),
        );
        resolved
    }
    // @cpt-end:cpt-cf-settings-service-flow-setting-declarations-read:p1:inst-decl-read-8

    /// Attach traits to a resolved set of declarations.
    async fn render(&self, declarations: Vec<Declaration>) -> Vec<RenderedDeclaration> {
        let traits = self.traits_for(&declarations).await;
        declarations
            .into_iter()
            .map(|declaration| pair(declaration, &traits))
            .collect()
    }

    /// Attach traits to one declaration.
    ///
    /// Separate from [`Self::render`] rather than a one-element call into it:
    /// taking the single element back out of a vector would be an unwrap that
    /// only the shape of this function proves safe.
    /// One declaration with its value type's resolved traits, for a response.
    pub async fn render_one(&self, declaration: Declaration) -> RenderedDeclaration {
        let traits = self.traits_for(std::slice::from_ref(&declaration)).await;
        pair(declaration, &traits)
    }

    /// Fetch one declaration, or report it absent.
    ///
    /// # Errors
    /// [`DomainError::NotFound`] when no such declaration exists **or** it falls
    /// outside the caller's administrative domain. The two are one answer by
    /// design: a distinct denial would confirm that a declaration the caller may
    /// not see exists.
    pub async fn get<C: DBRunner>(
        &self,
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
        Ok(self.render_one(found).await)
    }

    /// List declarations for the caller.
    ///
    /// # Errors
    /// [`DomainError::Validation`] when the query names an unmapped field, uses
    /// an unsupported operator, requests an unsupported option, or carries an
    /// undecodable cursor.
    pub async fn list<C: DBRunner>(
        &self,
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
            items: self.render(page.items).await,
            page_info: page.page_info,
            total_count: page.total_count,
        })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
