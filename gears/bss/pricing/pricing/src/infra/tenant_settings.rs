//! The tenant pricing settings read from the Settings Service.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use settings_service_sdk::{BulkSelector, SettingKey, SettingsReaderClient};
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use crate::domain::resolve::TenantDefaults;
use crate::domain::tenant_settings::{SettingsUnavailable, TenantSettings, TenantSettingsSource};
use crate::infra::reference_ticker::system_actor;
use crate::infra::settings_declarations::setting_keys;

/// How long one read of a tenant's settings may take before it counts as the Settings Service
/// being unavailable.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// [`TenantSettingsSource`] over the Settings Service client found in the `ClientHub` at the time
/// of each read.
pub struct SettingsServiceSource {
    hub: Arc<ClientHub>,
    read_timeout: Duration,
}

impl SettingsServiceSource {
    #[must_use]
    pub const fn new(hub: Arc<ClientHub>) -> Self {
        Self {
            hub,
            read_timeout: DEFAULT_READ_TIMEOUT,
        }
    }

    /// Replace [`DEFAULT_READ_TIMEOUT`].
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_read_timeout(mut self, read_timeout: Duration) -> Self {
        self.read_timeout = read_timeout;
        self
    }
}

#[async_trait]
impl TenantSettingsSource for SettingsServiceSource {
    async fn effective(&self, tenant_id: Uuid) -> Result<TenantSettings, SettingsUnavailable> {
        // Looked up at each read: the Settings Service may bind its client after this gear's
        // state is built.
        let reader = self
            .hub
            .try_get::<dyn SettingsReaderClient>()
            .ok_or_else(|| unavailable("no Settings Service client is bound"))?;
        let keys = setting_keys().map_err(|error| {
            unavailable(format!("a declared setting key does not parse: {error}"))
        })?;
        let actor = system_actor(tenant_id)
            .map_err(|error| refused("the system actor could not be built", &error))?;
        let read = reader.get_effective_bulk(
            &actor,
            BulkSelector::Keys(keys.to_vec()),
            format!("/tenants/{tenant_id}"),
        );
        let outcomes = tokio::time::timeout(self.read_timeout, read)
            .await
            .map_err(|_| unavailable("the Settings Service did not answer in time"))?
            .map_err(|error| refused("the read failed", &error))?;

        let mut values = HashMap::new();
        for outcome in outcomes {
            let answer = outcome.result.map_err(|error| {
                refused(
                    &format!("{} could not be read", outcome.key.leaf_slug()),
                    &error,
                )
            })?;
            values.insert(outcome.key, answer.value);
        }
        settings_from(keys, values)
    }
}

/// The value of `default_timing`.
#[derive(Deserialize)]
struct DefaultTiming {
    timing: Timing,
}

/// When a charge is billed. Any other text is a value of another shape.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Timing {
    Advance,
    Arrears,
}

impl Timing {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::Advance => "advance",
            Self::Arrears => "arrears",
        }
    }
}

/// The value of `default_gl`. A tenant that set no code stores no field.
#[derive(Deserialize)]
struct GlCode {
    #[serde(default, deserialize_with = "set_text")]
    code: Option<String>,
}

/// The value of `default_tax_category`. A tenant that set no category stores no field.
#[derive(Deserialize)]
struct TaxCategory {
    #[serde(default, deserialize_with = "set_text")]
    category: Option<String>,
}

/// The value of `invoice_line_templates`: one text per SKU type. A tenant that set no template for
/// a type stores no field.
#[derive(Deserialize)]
struct InvoiceLineTemplates {
    #[serde(default, deserialize_with = "set_text")]
    recurring: Option<String>,
    #[serde(default, deserialize_with = "set_text")]
    usage: Option<String>,
    #[serde(default, deserialize_with = "set_text")]
    one_time: Option<String>,
    #[serde(default, deserialize_with = "set_text")]
    bundle: Option<String>,
}

/// A text field that may be absent. An empty text stands for a field nobody set, as an absent
/// field does: a form that clears a field may send either. A field that is present is a text:
/// `null` is a value of another shape.
fn set_text<'de, D: Deserializer<'de>>(field: D) -> Result<Option<String>, D::Error> {
    Ok(Some(String::deserialize(field)?).filter(|text| !text.is_empty()))
}

/// The value of `offered_currencies`.
#[derive(Deserialize)]
struct OfferedCurrencies {
    currencies: Vec<String>,
}

/// A stored value read as the fields of its setting. A field the reader does not name is passed
/// over: a later revision of the setting's type may add one.
fn fields<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

/// The settings out of the values answered for `keys`. Every setting or none: one left out would
/// be taken for its default.
fn settings_from(
    keys: &[SettingKey],
    mut values: HashMap<SettingKey, Value>,
) -> Result<TenantSettings, SettingsUnavailable> {
    let mut settings = TenantSettings {
        defaults: TenantDefaults {
            default_timing: String::new(),
            default_gl: None,
            default_tax_category: None,
            invoice_line_templates: BTreeMap::new(),
        },
        offered_currencies: Vec::new(),
    };
    for key in keys {
        let name = key.leaf_slug();
        let value = values
            .remove(key)
            .ok_or_else(|| unavailable(format!("{name} was not answered")))?;
        let misshapen = || unavailable(format!("{name} holds a value of another shape"));
        let defaults = &mut settings.defaults;
        match name {
            "default_timing" => {
                let stored = fields::<DefaultTiming>(value).ok_or_else(misshapen)?;
                stored
                    .timing
                    .as_str()
                    .clone_into(&mut defaults.default_timing);
            }
            "default_gl" => {
                defaults.default_gl = fields::<GlCode>(value).ok_or_else(misshapen)?.code;
            }
            "default_tax_category" => {
                defaults.default_tax_category =
                    fields::<TaxCategory>(value).ok_or_else(misshapen)?.category;
            }
            "invoice_line_templates" => {
                // One text per SKU type, which is the key resolve looks a template up by.
                let stored = fields::<InvoiceLineTemplates>(value).ok_or_else(misshapen)?;
                defaults.invoice_line_templates = [
                    ("recurring", stored.recurring),
                    ("usage", stored.usage),
                    ("one_time", stored.one_time),
                    ("bundle", stored.bundle),
                ]
                .into_iter()
                .filter_map(|(kind, template)| Some((kind.to_owned(), template?)))
                .collect();
            }
            "offered_currencies" => {
                settings.offered_currencies = fields::<OfferedCurrencies>(value)
                    .ok_or_else(misshapen)?
                    .currencies;
            }
            _ => return Err(unavailable(format!("{name} is declared and not read"))),
        }
    }
    Ok(settings)
}

fn unavailable(detail: impl Into<String>) -> SettingsUnavailable {
    SettingsUnavailable {
        detail: detail.into(),
        diagnostic: None,
    }
}

/// The Settings Service answered with an error. An internal failure says why only in its
/// diagnostic, so that is kept beside the answer's text for the log.
fn refused(what: &str, error: &CanonicalError) -> SettingsUnavailable {
    SettingsUnavailable {
        detail: format!("{what}: {error}"),
        diagnostic: error.diagnostic().map(str::to_owned),
    }
}

/// A double of the Settings Service's reader for the tests of the settings reads.
#[cfg(any(test, feature = "test-support"))]
#[path = "tenant_settings_doubles.rs"]
pub mod doubles;

#[cfg(test)]
#[path = "tenant_settings_tests.rs"]
mod tenant_settings_tests;
