//! The gears of this process as the source of settings declared by their own
//! types.
//!
//! A gear publishes the type of its setting with its GTS manifest, and the
//! types registry holds it. The registry does not say which gear published a
//! type, and takes a revision or a deletion of it from any platform caller, so
//! what it holds is not evidence of what the owning gear declared. The
//! manifests of the gears linked into this process are: they are built from
//! the gears' own code, and nothing outside the process can change them.
//!
//! So a setting is declared from the document its gear carries here, resolved
//! against this service's own base — the fields of the value, the defaults and
//! the traits — and the registry's copy is only compared with it. A gear that
//! runs in another process declares nothing until the registry can say who
//! published a type.

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use gts::{GtsId, GtsRefValidation, GtsStore};
use serde_json::Value;
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::{SETTING_TYPE_BASE_V2, setting_type_base_v2_schema};
use toolkit::config::{ConfigProvider, gear_enabled};
use tracing::warn;

use crate::domain::contribution::{PublishedSetting, PublishedSettings};
use crate::domain::error::DomainError;
use crate::infra::type_validator::{PublishedType, PublishedTypeSource};
use crate::log_text::LogSafe;

/// [`PublishedSettings`] and [`PublishedTypeSource`] over the documents the
/// gears of this process publish.
pub struct ProcessPublishedSettings {
    /// One entry per setting type, sorted by id.
    settings: Vec<PublishedSetting>,
    /// What a value of each setting is checked against, by key.
    types: HashMap<String, PublishedType>,
    /// The setting types that do not resolve, each with the reason.
    unresolved: Vec<(String, String)>,
    /// Every setting type a gear of this process authored, by id, whether it
    /// resolves or not: what the registry's copy is compared with.
    authored: HashMap<String, Value>,
}

/// The key `id` spells when it names a setting declared by its own type.
fn setting_key(id: &str) -> Option<SettingKey> {
    SettingKey::parse(id)
        .ok()
        .filter(SettingKey::is_declared_by_type)
}

impl ProcessPublishedSettings {
    /// Read the setting types out of `documents`, the `(GTS id, authored
    /// document)` pairs of one or more manifests.
    ///
    /// Each is resolved the way the registry resolves it — the parent chain
    /// inlined, the traits merged with the base's defaults — over a store of
    /// these documents alone. The base is this service's own, whatever a
    /// manifest carries under its id, so the trait defaults are the ones this
    /// build states. A type that does not resolve is kept apart
    /// ([`Self::unresolved`]) and declares nothing.
    #[must_use]
    pub fn from_documents(documents: impl IntoIterator<Item = (GtsId, Value)>) -> Self {
        let mut authored: BTreeMap<String, Value> = BTreeMap::new();
        for (id, document) in documents {
            if id.is_type() {
                authored.entry(id.id().to_owned()).or_insert(document);
            }
        }
        authored.insert(
            SETTING_TYPE_BASE_V2.to_owned(),
            setting_type_base_v2_schema(),
        );

        let mut store = GtsStore::new();
        for (id, document) in &authored {
            // A document the store refuses fails the resolution of the types
            // that name it, and no other.
            store.register_schema(id, document).ok();
        }

        let mut settings = Vec::new();
        let mut types = HashMap::new();
        let mut unresolved = Vec::new();
        let mut setting_documents = HashMap::new();
        for (id, document) in &authored {
            if setting_key(id).is_none() {
                continue;
            }
            // Kept whatever the resolution says: a type that does not resolve
            // here is still this process's, and the registry's copy of it is
            // not another gear's.
            setting_documents.insert(id.clone(), document.clone());
            let resolved = store
                .validate_schema_with(id, GtsRefValidation::None)
                .and_then(|mut resolved| {
                    resolved.schema = store.resolve_schema_refs(&resolved.schema)?;
                    Ok(resolved)
                });
            match resolved {
                Ok(resolved) => {
                    settings.push(PublishedSetting {
                        type_id: id.clone(),
                        active: true,
                        content: document.clone(),
                        effective_traits: resolved.effective_traits.clone(),
                    });
                    types.insert(
                        id.clone(),
                        PublishedType {
                            resolved_schema: resolved.schema,
                            effective_traits: resolved.effective_traits,
                        },
                    );
                }
                Err(error) => unresolved.push((id.clone(), error.to_string())),
            }
        }
        Self {
            settings,
            types,
            unresolved,
            authored: setting_documents,
        }
    }

    /// Read the setting types of every gear linked into this process and
    /// enabled by `config`, each from the manifest it builds under `config`.
    ///
    /// A gear whose manifest does not build publishes nothing, and the runtime
    /// has said so before any `init`; here it costs that gear its settings and
    /// is logged.
    #[must_use]
    pub fn from_process(config: &dyn ConfigProvider) -> Self {
        let mut documents = Vec::new();
        for descriptor in toolkit::gts_publication::linked_descriptors() {
            // The runtime refused an invalid switch before any `init`.
            if matches!(gear_enabled(config, descriptor.gear), Ok(false)) {
                continue;
            }
            match descriptor.build_gts_manifest(config) {
                Ok(manifest) => documents.extend(manifest.documents().iter().cloned()),
                Err(error) => warn!(
                    gear = descriptor.gear,
                    error = %LogSafe(&format!("{error:#}")),
                    "a gear's GTS manifest does not build; its setting types are not declared"
                ),
            }
        }
        Self::from_documents(documents)
    }

    /// The setting types that do not resolve: the type id and the reason.
    #[must_use]
    pub fn unresolved(&self) -> &[(String, String)] {
        &self.unresolved
    }

    /// The document a gear of this process authored under `type_id`, whether
    /// it resolves or not.
    #[must_use]
    pub fn authored(&self, type_id: &str) -> Option<&Value> {
        self.authored.get(type_id)
    }
}

#[async_trait]
impl PublishedSettings for ProcessPublishedSettings {
    async fn list(&self) -> Result<Vec<PublishedSetting>, DomainError> {
        Ok(self.settings.clone())
    }
}

#[async_trait]
impl PublishedTypeSource for ProcessPublishedSettings {
    async fn published_type(&self, key: &SettingKey) -> Result<Option<PublishedType>, DomainError> {
        Ok(self.types.get(key.as_str()).cloned())
    }
}

/// How a setting type the registry holds differs from what the gears of this
/// process declare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Divergence {
    /// No gear of this process publishes the type, so nothing is declared
    /// from it.
    NotOfThisProcess,
    /// The registry holds another document than the gear of this process
    /// authored. The declaration follows the gear's.
    Revised,
    /// The registry holds the type as deleted. The setting stays declared.
    Deleted,
}

/// The registry's setting types compared with the ones this process declares.
///
/// The comparison changes nothing: it exists so that a revision or a deletion
/// the owning gear did not make is seen in the log.
pub struct PublishedTypeWatch {
    registry: std::sync::Arc<dyn PublishedSettings>,
    process: std::sync::Arc<ProcessPublishedSettings>,
}

impl PublishedTypeWatch {
    /// Compare what `registry` lists with what `process` declares.
    pub fn new(
        registry: std::sync::Arc<dyn PublishedSettings>,
        process: std::sync::Arc<ProcessPublishedSettings>,
    ) -> Self {
        Self { registry, process }
    }

    /// Every setting type the registry holds otherwise than this process
    /// declares it, by type id.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the registry cannot be reached.
    pub async fn divergences(&self) -> Result<Vec<(String, Divergence)>, DomainError> {
        let mut found = Vec::new();
        for listed in self.registry.list().await? {
            if setting_key(&listed.type_id).is_none() {
                continue;
            }
            let divergence = match self.process.authored(&listed.type_id) {
                None => Divergence::NotOfThisProcess,
                Some(_) if !listed.active => Divergence::Deleted,
                Some(authored) if *authored != listed.content => Divergence::Revised,
                Some(_) => continue,
            };
            found.push((listed.type_id, divergence));
        }
        Ok(found)
    }
}

#[cfg(test)]
#[path = "process_published_settings_tests.rs"]
mod process_published_settings_tests;
