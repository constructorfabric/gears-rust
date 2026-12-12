//! The setting types the gears of this process handed in.
//!
//! A gear declares a setting by handing the setting's own type to
//! `SettingsContributionClient::register_settings`, a JSON Schema document
//! it states nowhere else. The call is the declaration, and the place the
//! type reaches the registry from (`setting_type_registration`). The
//! registry's copy of the type is not read: the registry does not say which
//! gear published a type, and takes a revision or a deletion of it from any
//! platform caller, so what it holds is not evidence of what the owning gear
//! declared. The document a gear hands over in this process is.
//!
//! [`resolve`] reads the documents of one call: each is resolved against this
//! service's own base, the way the registry resolves it, and may name the
//! types the code of this process declares. [`SettingTypes`]
//! keeps what a value of each such setting is checked against, for as long as
//! the process runs; a gear hands its types in again at every start.
//!
//! A type is kept in two steps. While its call is being reconciled it is
//! *staged*: the reconcile checks the default and the stored values against
//! it ([`SettingTypes::during_reconcile`]), and no value write sees it. It is
//! *held*, for the value writes, once its declaration is reconciled; a type
//! whose declaration is refused is never held, and what was held before it
//! stays.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use gts::{GtsRefValidation, GtsStore};
use serde_json::Value;
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::{SETTING_TYPE_BASE_V2, setting_type_base_v2_schema};

use crate::domain::contribution::published::Refusal;
use crate::domain::contribution::{PublishedSetting, reason};
use crate::domain::error::DomainError;
use crate::infra::type_validator::{PublishedType, PublishedTypeSource};

/// The scheme a GTS document names itself under in `$id`.
const GTS_SCHEME: &str = "gts://";

/// One document of a call, read as the type of a setting.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedSettingType {
    /// The document's `$id` as the caller wrote it.
    pub supplied: String,
    /// The key the type's id spells.
    pub key: SettingKey,
    /// The document and its effective traits: what the declaration is read
    /// from.
    pub setting: PublishedSetting,
    /// What a value of the setting is checked against.
    pub published: PublishedType,
    /// The keys of the other documents of the call this one refers to. It
    /// was resolved over them, so it stands only while they do.
    pub refers_to: BTreeSet<String>,
}

/// The keys among `call` that `document`, the type of `own`, refers to with
/// a `$ref`.
fn referred(document: &Value, own: &str, call: &HashSet<String>) -> BTreeSet<String> {
    fn collect(schema: &Value, own: &str, call: &HashSet<String>, found: &mut BTreeSet<String>) {
        match schema {
            Value::Object(keywords) => {
                for (keyword, operand) in keywords {
                    match operand.as_str() {
                        Some(target) if keyword == "$ref" => {
                            let id = without_scheme(target);
                            let id = id.split_once('#').map_or(id, |(id, _)| id);
                            if id != own && call.contains(id) {
                                found.insert(id.to_owned());
                            }
                        }
                        _ => collect(operand, own, call, found),
                    }
                }
            }
            Value::Array(schemas) => {
                for schema in schemas {
                    collect(schema, own, call, found);
                }
            }
            _ => {}
        }
    }
    let mut found = BTreeSet::new();
    collect(document, own, call, &mut found);
    found
}

/// A document of a call that is not the type of a setting: what the caller is
/// told it by, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadSettingType {
    /// The document's `$id` as the caller wrote it, or its position in the
    /// call (`#0`) when it states none.
    pub named: String,
    /// The reason from [`reason`] and the detail.
    pub refusal: Refusal,
}

/// The id a document states, as the caller wrote it.
fn supplied_id(document: &Value) -> Option<&str> {
    document.get("$id").and_then(Value::as_str)
}

/// An id without the scheme a GTS document may name itself under.
fn without_scheme(id: &str) -> &str {
    id.strip_prefix(GTS_SCHEME).unwrap_or(id)
}

/// The keys the documents of one call spell: of each document that names a
/// setting declared by its own type, in the order they were handed in.
#[must_use]
pub fn stated_keys(documents: &[Value]) -> Vec<SettingKey> {
    documents
        .iter()
        .filter_map(|document| setting_key(without_scheme(supplied_id(document)?)))
        .collect()
}

/// The key `id` spells when it names a setting declared by its own type.
fn setting_key(id: &str) -> Option<SettingKey> {
    SettingKey::parse(id)
        .ok()
        .filter(SettingKey::is_declared_by_type)
}

fn unread(named: &str, code: &'static str, message: String) -> UnreadSettingType {
    UnreadSettingType {
        named: named.to_owned(),
        refusal: (code, message),
    }
}

/// Read the documents of one call as setting types, in the order they were
/// handed in.
///
/// Each is resolved the way the registry resolves it — the parent chain
/// inlined, the traits checked against the base's vocabulary and merged with
/// its defaults — over this service's own base, the types the code of this
/// process declares (`linked_types`) and the setting types of the same
/// call. The registry is not asked. The base is never the caller's: a
/// document under the base's own id is not a setting type and is refused like
/// any other.
///
/// A document that is not a setting type, states an id a document before it
/// stated, or does not resolve is reported and costs no other document its
/// reading.
#[must_use]
pub fn resolve(documents: &[Value]) -> Vec<Result<ResolvedSettingType, UnreadSettingType>> {
    resolve_owned(documents, &BTreeSet::new())
}

/// [`resolve`], with the keys in `foreign` refused as another module's
/// (`not_owner`) before anything is read from their documents: such a
/// document is not among the types the other documents of the call are
/// resolved over, so it cannot stand in for the type its owner handed in.
#[must_use]
pub fn resolve_owned(
    documents: &[Value],
    foreign: &BTreeSet<String>,
) -> Vec<Result<ResolvedSettingType, UnreadSettingType>> {
    // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-2
    let mut store = linked_types();

    let mut seen = HashSet::new();
    let mut named = Vec::with_capacity(documents.len());
    for (position, document) in documents.iter().enumerate() {
        let Some(supplied) = supplied_id(document) else {
            named.push(Err(unread(
                &format!("#{position}"),
                reason::NOT_A_SETTING_TYPE,
                "the document states no `$id`".to_owned(),
            )));
            continue;
        };
        let id = without_scheme(supplied);
        let Some(key) = setting_key(id) else {
            named.push(Err(unread(
                supplied,
                reason::NOT_A_SETTING_TYPE,
                format!(
                    "`{id}` is not the type of a setting: a setting type is named \
                     `{SETTING_TYPE_BASE_V2}<vendor>.<package>.<category>.<name>.vN~`"
                ),
            )));
            continue;
        };
        if !seen.insert(key.to_string()) {
            named.push(Err(unread(
                supplied,
                reason::NOT_A_SETTING_TYPE,
                format!("`{id}` is handed in twice in one call"),
            )));
            continue;
        }
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-3
        if foreign.contains(key.as_str()) {
            named.push(Err(unread(
                supplied,
                reason::NOT_OWNER,
                format!("`{key}` is owned by another module"),
            )));
            continue;
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-3
        named.push(match store.register_schema(key.as_str(), document) {
            Ok(()) => Ok((supplied, key, document)),
            Err(error) => Err(unread(
                supplied,
                reason::SETTING_TYPE_INVALID,
                format!("`{id}` is not a GTS type: {error}"),
            )),
        });
    }

    named
        .into_iter()
        .map(|named| {
            let (supplied, key, document) = named?;
            let resolved = store
                .validate_schema_with(key.as_str(), GtsRefValidation::None)
                .and_then(|mut resolved| {
                    resolved.schema = store.resolve_schema_refs(&resolved.schema)?;
                    Ok(resolved)
                })
                .map_err(|error| {
                    unread(
                        supplied,
                        reason::SETTING_TYPE_INVALID,
                        format!("`{key}` does not resolve as a setting type: {error}"),
                    )
                })?;
            let setting = PublishedSetting {
                type_id: key.to_string(),
                content: document.clone(),
                effective_traits: resolved.effective_traits.clone(),
            };
            let published = PublishedType {
                resolved_schema: resolved.schema,
                effective_traits: resolved.effective_traits,
            };
            let refers_to = referred(document, key.as_str(), &seen);
            Ok(ResolvedSettingType {
                supplied: supplied.to_owned(),
                key,
                setting,
                published,
                refers_to,
            })
        })
        .collect()
    // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-2
}

/// The types a setting type may name: the ones the code linked into this
/// process declares — this service's value-type catalogue among them — under
/// this service's own base.
///
/// Read from the link-time inventory, which is built from the gears' code and
/// which nothing outside the process can change. A setting type is not taken
/// from it: a setting is declared by the type its gear hands in.
fn linked_types() -> GtsStore {
    let mut store = GtsStore::new();
    // The base goes in first and under its own id, so nothing can stand in
    // for it.
    store
        .register_schema(SETTING_TYPE_BASE_V2, &setting_type_base_v2_schema())
        .ok();
    for entry in toolkit_gts::inventory::iter::<toolkit_gts::InventoryTypeSchema> {
        if entry.type_id == SETTING_TYPE_BASE_V2 || setting_key(entry.type_id).is_some() {
            continue;
        }
        // A declaration that is no schema fails the resolution of the types
        // that name it, and no other.
        if let Ok(schema) = serde_json::from_str::<Value>((entry.schema_fn)().as_str()) {
            store.register_schema(entry.type_id, &schema).ok();
        }
    }
    store
}

/// What a value of each type-declared setting is checked against in this
/// process: the type its owning gear handed in last.
///
/// Empty at start and filled by the calls, so a setting whose gear has not
/// handed its type in to this process — the gear is not part of the build any
/// more, or has not reached its `init` yet — has an unknown type here, and a
/// value of it is refused rather than taken unchecked.
#[derive(Default)]
pub struct SettingTypes {
    held: Mutex<HashMap<String, PublishedType>>,
    /// The types of the call being reconciled, which no value write reads.
    staged: Mutex<HashMap<String, PublishedType>>,
}

impl SettingTypes {
    /// No type held yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Check the values of `key` against `published` from now on. `true`
    /// when that changes what a value of `key` is checked against.
    pub fn hold(&self, key: &SettingKey, published: PublishedType) -> bool {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if held.get(key.as_str()) == Some(&published) {
            return false;
        }
        held.insert(key.to_string(), published);
        true
    }

    /// Keep `published` as the type of `key` for the reconcile of the call
    /// that handed it in, and for nothing else.
    pub fn stage(&self, key: &SettingKey, published: PublishedType) {
        self.staged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_string(), published);
    }

    /// Drop what [`Self::stage`] kept: the call is over.
    pub fn unstage_all(&self) {
        self.staged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// The types as the reconcile of a call reads them: the type the call
    /// handed in for a key, and the held one for every other key.
    #[must_use]
    pub fn during_reconcile(self: &Arc<Self>) -> Arc<dyn PublishedTypeSource> {
        Arc::new(DuringReconcile(Arc::clone(self)))
    }
}

/// [`SettingTypes::during_reconcile`].
struct DuringReconcile(Arc<SettingTypes>);

#[async_trait]
impl PublishedTypeSource for DuringReconcile {
    async fn published_type(&self, key: &SettingKey) -> Result<Option<PublishedType>, DomainError> {
        let staged = self
            .0
            .staged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key.as_str())
            .cloned();
        match staged {
            Some(staged) => Ok(Some(staged)),
            None => self.0.published_type(key).await,
        }
    }
}

#[async_trait]
impl PublishedTypeSource for SettingTypes {
    async fn published_type(&self, key: &SettingKey) -> Result<Option<PublishedType>, DomainError> {
        Ok(self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key.as_str())
            .cloned())
    }
}

#[cfg(test)]
#[path = "setting_types_tests.rs"]
mod setting_types_tests;
