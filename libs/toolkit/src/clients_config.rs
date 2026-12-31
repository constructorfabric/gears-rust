//! `gears.<gear>.clients`: settings for the clients a gear builds through
//! wiring, kept apart from the gear's own `config`.
//!
//! ```yaml
//! gears:
//!   orders:
//!     clients:
//!       defaults:            # tuning for every client of this gear
//!         timeout: "5s"
//!       consumes:
//!         billing:           # #[toolkit::consumes(from = "billing")]
//!           timeout: "2s"
//!           options:         # owned and parsed by the SDK of the contract
//!             cache: { max_entries: 1024 }
//!       provides:
//!         payment_api:       # #[toolkit::provides], contract in snake case
//!           transport: rest
//!           endpoint: "http://payments:8080"
//! ```
//!
//! `defaults` holds tuning keys only and is merged under each entry key by
//! key, nested objects included; the entry wins. Unknown keys are rejected
//! with their full path. The `options` of a `consumes` entry are checked here
//! only to be an object; the SDK of the consumed contract parses them when the
//! client is wired
//! ([`ConsumedClient`](toolkit_contract::runtime::client_options::ConsumedClient)).

use serde_json::{Map, Value};
use toolkit_contract::runtime::client_options::ClientOptionsBlock;
use toolkit_contract::wiring::ClientTuning;
pub use toolkit_contract::wiring::{ClientWiring, ConsumerWiring};

use crate::config::ConfigProvider;

/// Key of the section in a gear's entry.
pub const CLIENTS_KEY: &str = "clients";

const SECTION_KEYS: &[&str] = &["defaults", "consumes", "provides"];
const OPTIONS_KEY: &str = "options";
const CONSUMER_KEYS: &[&str] = &["endpoint", "grpc_endpoint", OPTIONS_KEY];
const PROVIDED_KEYS: &[&str] = &["transport", "endpoint"];

/// The settings for the client gear `owner` uses to consume `dep`:
/// `clients.consumes.<dep>` over `clients.defaults`. `None` when neither is
/// set (the dep keeps discovery and default tuning).
///
/// The entry's `options` are only checked to be an object. They are not part of
/// the result: the runtime hands them to the wire fn apart from the tuning.
///
/// # Errors
/// The section or the entry is malformed: not an object, an unknown key, or a
/// value that does not deserialize.
pub fn consumer_wiring(
    cfg: &dyn ConfigProvider,
    owner: &str,
    dep: &str,
) -> anyhow::Result<Option<ConsumerWiring>> {
    let Some(section) = section(cfg, owner)? else {
        return Ok(None);
    };
    let path = format!("gears.{owner}.clients.consumes.{dep}");
    let entry = entry(section, "consumes", dep, owner)?;
    if entry.is_none() && section.get("defaults").is_none() {
        return Ok(None);
    }
    let mut merged = merged(section, entry, &path, CONSUMER_KEYS)?;
    if let Some(options) = merged.remove(OPTIONS_KEY).filter(|v| !v.is_null()) {
        as_object(&options, &format!("{path}.{OPTIONS_KEY}"))?;
    }
    serde_json::from_value(Value::Object(merged))
        .map(Some)
        .map_err(|e| anyhow::anyhow!("{path}: {e}"))
}

/// The unparsed `options` of gear `owner`'s `clients.consumes.<dep>` entry;
/// `None` when unset or `null`, and for a malformed entry, whose error
/// [`consumer_wiring`] reports.
pub(crate) fn consumer_options(
    cfg: &dyn ConfigProvider,
    owner: &str,
    dep: &str,
) -> Option<ClientOptionsBlock> {
    let options = consumes(cfg, owner)?.get(dep)?.get(OPTIONS_KEY)?;
    options
        .is_object()
        .then(|| ClientOptionsBlock::new(options.clone()))
}

/// The deps whose `clients.consumes.<dep>` entry of gear `owner` sets non-empty
/// `options`. One that is not an object counts: only [`consumer_wiring`]
/// refuses it, and nothing calls that for a dep without a client.
pub(crate) fn deps_with_options<'a>(cfg: &'a dyn ConfigProvider, owner: &str) -> Vec<&'a str> {
    consumes(cfg, owner)
        .into_iter()
        .flatten()
        .filter(|(_, entry)| {
            entry
                .get(OPTIONS_KEY)
                .is_some_and(|options| !ClientOptionsBlock::new(options.clone()).is_empty())
        })
        .map(|(dep, _)| dep.as_str())
        .collect()
}

/// Warn that no client of gear `owner` read its non-empty `options` for `dep`.
/// Nothing else would tell the operator that the block has no effect, and that
/// a mistake in it was not found. Names the path, never the content.
pub(crate) fn warn_unread_options(owner: &str, dep: &str) {
    tracing::warn!(
        gear = owner,
        dep,
        path = %format_args!("gears.{owner}.clients.consumes.{dep}.options"),
        "the client options are not read by any client, so they are neither validated nor \
         applied: the gear wired no client for this dependency (it consumes no contract of it, \
         or has nothing to publish to it), or only clients without options"
    );
}

fn consumes<'a>(cfg: &'a dyn ConfigProvider, owner: &str) -> Option<&'a Map<String, Value>> {
    cfg.get_gear_config(owner)?
        .get(CLIENTS_KEY)?
        .get("consumes")?
        .as_object()
}

/// The wiring gear `gear` uses for the contract it provides under `key` (the
/// trait name in snake case): `clients.provides.<key>` over
/// `clients.defaults`. [`ClientWiring::Local`] when the entry is absent;
/// `defaults` alone does not make a contract remote.
///
/// # Errors
/// The section or the entry is malformed: not an object, an unknown key, or a
/// value that does not deserialize.
pub fn provided_wiring(
    cfg: &dyn ConfigProvider,
    gear: &str,
    key: &str,
) -> anyhow::Result<ClientWiring> {
    let Some(section) = section(cfg, gear)? else {
        return Ok(ClientWiring::Local);
    };
    let Some(entry) = entry(section, "provides", key, gear)? else {
        return Ok(ClientWiring::Local);
    };
    let path = format!("gears.{gear}.clients.provides.{key}");
    let merged = merged(section, Some(entry), &path, PROVIDED_KEYS)?;
    serde_json::from_value(Value::Object(merged)).map_err(|e| anyhow::anyhow!("{path}: {e}"))
}

/// The gear's `clients` object, with its own keys and `defaults` checked.
fn section<'a>(
    cfg: &'a dyn ConfigProvider,
    gear: &str,
) -> anyhow::Result<Option<&'a Map<String, Value>>> {
    let Some(value) = cfg
        .get_gear_config(gear)
        .and_then(|entry| entry.get(CLIENTS_KEY))
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    let section = as_object(value, &format!("gears.{gear}.clients"))?;
    check_keys(section, &format!("gears.{gear}.clients"), SECTION_KEYS, &[])?;
    if let Some(defaults) = section.get("defaults") {
        let path = format!("gears.{gear}.clients.defaults");
        check_keys(as_object(defaults, &path)?, &path, ClientTuning::KEYS, &[])?;
    }
    Ok(Some(section))
}

/// `clients.<group>.<name>`, required to be an object when present.
fn entry<'a>(
    section: &'a Map<String, Value>,
    group: &str,
    name: &str,
    gear: &str,
) -> anyhow::Result<Option<&'a Map<String, Value>>> {
    let Some(entries) = section.get(group) else {
        return Ok(None);
    };
    let entries = as_object(entries, &format!("gears.{gear}.clients.{group}"))?;
    entries
        .get(name)
        .map(|e| as_object(e, &format!("gears.{gear}.clients.{group}.{name}")))
        .transpose()
}

/// `defaults` with `entry` merged over it, after checking the entry's keys.
fn merged(
    section: &Map<String, Value>,
    entry: Option<&Map<String, Value>>,
    path: &str,
    own_keys: &[&str],
) -> anyhow::Result<Map<String, Value>> {
    let mut merged = section
        .get("defaults")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(entry) = entry {
        check_keys(entry, path, ClientTuning::KEYS, own_keys)?;
        merge_into(&mut merged, entry);
    }
    Ok(merged)
}

/// Merge `over` into `base` key by key; nested objects merge, anything else
/// replaces.
fn merge_into(base: &mut Map<String, Value>, over: &Map<String, Value>) {
    for (key, value) in over {
        match (base.get_mut(key), value) {
            (Some(Value::Object(b)), Value::Object(o)) => merge_into(b, o),
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

fn as_object<'a>(value: &'a Value, path: &str) -> anyhow::Result<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("{path} must be an object"))
}

fn check_keys(
    object: &Map<String, Value>,
    path: &str,
    known: &[&str],
    also: &[&str],
) -> anyhow::Result<()> {
    for key in object.keys() {
        if !known.contains(&key.as_str()) && !also.contains(&key.as_str()) {
            let mut all: Vec<&str> = known.iter().chain(also).copied().collect();
            all.sort_unstable();
            anyhow::bail!("{path}.{key}: unknown key; known keys: {}", all.join(", "));
        }
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "clients_config_tests.rs"]
mod clients_config_tests;
