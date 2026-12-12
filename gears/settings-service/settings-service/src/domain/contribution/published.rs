//! Settings declared by their own types.
//!
//! A gear that owns a setting writes one GTS type for it, derived from
//! [`SETTING_TYPE_BASE_V2`], and hands the document to `register_settings`
//! from its init. The declaration is read off the document handed in, and
//! reconciled as a contributed one. The type is
//! the single statement of the setting — the fields of its value, their
//! defaults, its label and its traits — so the gear has no second description
//! of it to keep in step.
//!
//! The registry's copy of the type is for those who read types, and is put
//! there by this service from the same call. The registry does not say who
//! published a type, so nothing is declared from its copy and it is not read
//! here.
//!
//! [`SETTING_TYPE_BASE_V2`]: settings_service_sdk::gts::SETTING_TYPE_BASE_V2

use regex::Regex;
use serde_json::{Map, Value};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::{PUBLISHED_SETTING_BASES, VALUE_PROPERTY};
use settings_service_sdk::models::{
    ContributedClassification, ContributedDeclaration, ScopeClass, SettingMode,
};
use toolkit_macros::domain_model;

use super::reason;
use crate::domain::declaration::admin::is_empty_placeholder;

/// The GTS keyword a type marks itself abstract with.
const ABSTRACT_MARKER: &str = "x-gts-abstract";

/// One setting type a gear handed in, resolved against this service's base.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct PublishedSetting {
    /// The type's GTS id.
    pub type_id: String,
    /// The document its gear authored.
    pub content: Value,
    /// Its traits merged with the base's defaults.
    pub effective_traits: Value,
}

/// Why a setting type does not make a declaration: a stable reason from
/// [`reason`] and the detail.
pub type Refusal = (&'static str, String);

/// Whether the version of the key's derived half is a major and nothing
/// more: `…<name>.v2~`, and not `…<name>.v2.0~`.
fn has_bare_major(key: &SettingKey) -> bool {
    key.derived_half()
        .trim_end_matches('~')
        .rsplit_once(".v")
        .is_some_and(|(_, major)| {
            major.bytes().all(|b| b.is_ascii_digit()) && major.parse::<u32>().is_ok()
        })
}

fn text(traits: &Value, name: &str) -> Result<Option<String>, Refusal> {
    match traits.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err((
            reason::TRAITS_INVALID,
            format!("trait `{name}` must be a string"),
        )),
    }
}

fn flag(traits: &Value, name: &str) -> Result<Option<bool>, Refusal> {
    match traits.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err((
            reason::TRAITS_INVALID,
            format!("trait `{name}` must be a boolean"),
        )),
    }
}

fn unknown(name: &str, found: &str, known: &str) -> Refusal {
    (
        reason::TRAITS_INVALID,
        format!("trait `{name}` is `{found}`; it is one of {known}"),
    )
}

/// The fields of the record that are the service's own: a setting type
/// states its value and leaves these alone.
const RECORD_FIELDS: [&str; 3] = ["tenant_id", "subject_type", "subject_id"];

/// The places a schema states what holds of every instance: the schema, and
/// each member of its `allOf`, at any depth, in document order. Both
/// spellings of a derived type are valid GTS, a member may
/// itself be an `allOf`, and the reference to the base is a member that
/// states nothing here. A default is read from these and from nowhere else:
/// what a member of `anyOf` or `oneOf` states holds of some values only.
fn levels(content: &Value) -> Vec<&Value> {
    let mut found = Vec::new();
    let mut pending = vec![content];
    while let Some(level) = pending.pop() {
        found.push(level);
        if let Some(members) = level.get("allOf").and_then(Value::as_array) {
            // Reversed, so the stack gives the members back in their order.
            pending.extend(members.iter().rev());
        }
    }
    found
}

/// The keywords that put a schema on the very instance their holder is put
/// on. A type may state something of the record under any of them.
const IN_PLACE_LISTS: [&str; 3] = ["allOf", "anyOf", "oneOf"];
const IN_PLACE_SCHEMAS: [&str; 4] = ["not", "if", "then", "else"];

/// The keywords that tie the presence of one field to another field or to a
/// schema of the whole record: the draft-07 spelling and the two it was
/// split into.
const DEPENDENCIES: [&str; 3] = ["dependencies", "dependentRequired", "dependentSchemas"];

/// The keywords that judge every field their level does not name.
const UNNAMED_FIELDS: [&str; 2] = ["additionalProperties", "unevaluatedProperties"];

/// The keywords that judge the record as one thing, the tenant and the
/// subject with it.
const WHOLE_RECORD: [&str; 5] = [
    "propertyNames",
    "minProperties",
    "maxProperties",
    "const",
    "enum",
];

/// Whether `schema` accepts everything.
fn states_nothing(schema: &Value) -> bool {
    match schema {
        Value::Bool(accepts) => *accepts,
        Value::Object(keywords) => keywords.is_empty(),
        _ => false,
    }
}

/// The record field among `names`, when one is there.
fn record_field<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    names
        .into_iter()
        .find_map(|name| RECORD_FIELDS.into_iter().find(|field| *field == name))
}

/// What one level of a type states of the record beyond its `value`.
fn stated_of_the_record(level: &Value) -> Option<String> {
    let named = level
        .get("properties")
        .and_then(Value::as_object)
        .and_then(|properties| record_field(properties.keys().map(String::as_str)))
        .or_else(|| {
            level
                .get("required")
                .and_then(Value::as_array)
                .and_then(|required| record_field(required.iter().filter_map(Value::as_str)))
        });
    if let Some(field) = named {
        return Some(format!("`{field}`"));
    }
    if let Some(patterns) = level.get("patternProperties").and_then(Value::as_object) {
        for pattern in patterns.keys() {
            // A pattern this reader cannot read may name any field.
            let Ok(matcher) = Regex::new(pattern) else {
                return Some(format!(
                    "the fields of the record the pattern `{pattern}` names"
                ));
            };
            if let Some(field) = RECORD_FIELDS
                .into_iter()
                .find(|field| matcher.is_match(field))
            {
                return Some(format!("`{field}` with the pattern `{pattern}`"));
            }
        }
    }
    for keyword in DEPENDENCIES {
        let Some(dependencies) = level.get(keyword).and_then(Value::as_object) else {
            continue;
        };
        for (name, dependent) in dependencies {
            let named = record_field([name.as_str()]).or_else(|| {
                dependent
                    .as_array()
                    .and_then(|names| record_field(names.iter().filter_map(Value::as_str)))
            });
            if let Some(field) = named {
                return Some(format!("`{field}` with `{keyword}`"));
            }
        }
    }
    for keyword in UNNAMED_FIELDS {
        if level.get(keyword).is_some_and(|rest| !states_nothing(rest)) {
            return Some(format!(
                "every field of the record it does not name, with `{keyword}`"
            ));
        }
    }
    WHOLE_RECORD
        .into_iter()
        .find(|keyword| level.get(keyword).is_some())
        .map(|keyword| format!("the record as a whole, with `{keyword}`"))
}

/// Whether `target` names one of the bases a setting type derives from.
fn is_setting_base(target: &str) -> bool {
    let id = target.strip_prefix("gts://").unwrap_or(target);
    PUBLISHED_SETTING_BASES.contains(&id)
}

/// What a type states of the record beyond its `value`, when it states
/// anything.
///
/// Which tenant and which subject a value belongs to is decided where the
/// value is written, from the declaration's scope class, and a value is
/// checked in a record that carries no tenant of its own and no subject. A
/// type that narrows those fields states a rule nothing here would enforce,
/// so it is not declared rather than declared without its rule.
///
/// Every place a schema is put on the record itself is read: the document,
/// the members of `allOf`, `anyOf` and `oneOf`, the schemas under `not`,
/// `if`, `then` and `else`, a schema a dependency states, and whatever a
/// `$ref` inside the document leads to, at any depth. The reference to the
/// base is the one way out of the document: the base states the record. Any
/// other reference at the level of the record is read as a constraint,
/// because the document it names is not here to be read. What is under
/// `value` is the setting's own and is not looked at.
fn constrained_record(content: &Value) -> Option<String> {
    let mut read: Vec<&Value> = Vec::new();
    let mut pending = vec![content];
    while let Some(level) = pending.pop() {
        // A document may refer to itself; each level is read once.
        if read.iter().any(|seen| std::ptr::eq(*seen, level)) {
            continue;
        }
        read.push(level);
        if let Some(stated) = stated_of_the_record(level) {
            return Some(stated);
        }
        for keyword in IN_PLACE_LISTS {
            if let Some(members) = level.get(keyword).and_then(Value::as_array) {
                pending.extend(members);
            }
        }
        for keyword in IN_PLACE_SCHEMAS {
            pending.extend(level.get(keyword));
        }
        for keyword in DEPENDENCIES {
            if let Some(dependencies) = level.get(keyword).and_then(Value::as_object) {
                pending.extend(
                    dependencies
                        .values()
                        .filter(|dependent| dependent.is_object()),
                );
            }
        }
        let Some(target) = level.get("$ref").and_then(Value::as_str) else {
            continue;
        };
        if is_setting_base(target) {
            continue;
        }
        match target
            .strip_prefix('#')
            .and_then(|pointer| content.pointer(pointer))
        {
            Some(referred) => pending.push(referred),
            None => {
                return Some(format!(
                    "the record through a reference to `{target}`, which is not read here"
                ));
            }
        }
    }
    None
}

/// The `default` a schema states of itself: its own, or the one a member of
/// its `allOf` states, the later member being the narrower statement.
fn own_default(schema: &Value) -> Option<&Value> {
    levels(schema)
        .into_iter()
        .rev()
        .find_map(|level| level.get("default"))
}

/// The defaults the fields of `schema` state, as one object: a field's own
/// `default`, or for an object field that states none, the defaults of its
/// fields. A field with neither is left out.
///
/// The fields are read wherever the schema states them: its own
/// `properties` and those of each member of its `allOf`, at any depth. What
/// two members state of one object field is put together field by field.
fn field_defaults(schema: &Value) -> Map<String, Value> {
    let mut defaults = Map::new();
    for level in levels(schema) {
        let Some(properties) = level.get("properties").and_then(Value::as_object) else {
            continue;
        };
        let mut stated = Map::new();
        for (name, field) in properties {
            if let Some(default) = own_default(field) {
                stated.insert(name.clone(), default.clone());
            } else {
                let nested = field_defaults(field);
                if !nested.is_empty() {
                    stated.insert(name.clone(), Value::Object(nested));
                }
            }
        }
        merge_defaults(&mut defaults, stated);
    }
    defaults
}

/// Adds `more` to `defaults`. Where both state an object under one field the
/// two are put together field by field, so each member of an `allOf` may
/// state part of one object; anywhere else what `more` states replaces what
/// was there, the later member being the narrower statement.
fn merge_defaults(defaults: &mut Map<String, Value>, more: Map<String, Value>) {
    for (name, default) in more {
        match (defaults.get_mut(&name), default) {
            (Some(Value::Object(held)), Value::Object(added)) => merge_defaults(held, added),
            (_, default) => {
                defaults.insert(name, default);
            }
        }
    }
}

/// The Schema Default a type states.
///
/// A `default` on `value` itself is the whole of it, wherever the type
/// states `value`; of several the last in document order is taken, as among
/// the members of `value` itself ([`own_default`]). Otherwise it is put
/// together from the defaults of the fields of `value`, across every place
/// the type states them, and is the empty object when no field states one.
/// Whether the result is a valid value is judged with every other default,
/// when the declaration is reconciled.
fn schema_default(content: &Value) -> Value {
    let mut whole = None;
    let mut composed = Map::new();
    for level in levels(content) {
        let Some(value) = level
            .get("properties")
            .and_then(|properties| properties.get(VALUE_PROPERTY))
        else {
            continue;
        };
        match own_default(value) {
            Some(stated) => whole = Some(stated),
            None => merge_defaults(&mut composed, field_defaults(value)),
        }
    }
    whole.map_or(Value::Object(composed), Value::clone)
}

/// The keywords under which a schema holds other schemas by name. A name
/// there is a field's or a definition's, and not a keyword.
const NAMED_SCHEMAS: [&str; 5] = [
    "properties",
    "patternProperties",
    "definitions",
    "$defs",
    "dependencies",
];

/// The keywords whose operand is data and no schema.
const DATA: [&str; 4] = ["const", "enum", "examples", "required"];

/// Whether `content` states, anywhere in what it says of `value`, a
/// `default` other than the empty placeholder.
fn states_a_default_that_is_not_empty(content: &Value) -> bool {
    fn within(schema: &Value) -> bool {
        match schema {
            Value::Object(keywords) => keywords.iter().any(|(keyword, operand)| {
                if keyword == "default" {
                    !is_empty_placeholder(operand)
                } else if NAMED_SCHEMAS.contains(&keyword.as_str()) {
                    operand
                        .as_object()
                        .is_some_and(|named| named.values().any(within))
                } else if DATA.contains(&keyword.as_str()) {
                    false
                } else {
                    within(operand)
                }
            }),
            Value::Array(schemas) => schemas.iter().any(within),
            _ => false,
        }
    }
    fn of_the_value(level: &Value) -> bool {
        let Some(keywords) = level.as_object() else {
            return false;
        };
        keywords
            .iter()
            .any(|(keyword, operand)| match keyword.as_str() {
                "properties" => operand.get(VALUE_PROPERTY).is_some_and(within),
                keyword if IN_PLACE_LISTS.contains(&keyword) => operand
                    .as_array()
                    .is_some_and(|members| members.iter().any(of_the_value)),
                keyword if IN_PLACE_SCHEMAS.contains(&keyword) => of_the_value(operand),
                _ => false,
            })
    }
    of_the_value(content)
}

/// The declaration a setting type states.
///
/// The key is the type's id; the value type is the key itself, because the
/// value's shape is the type's own `value`; the Schema Default is put together
/// from the defaults of its fields; the label and the description are `title`
/// and `description`; the rest is read from the traits. The traits were
/// checked against the base's vocabulary when the type was resolved, so a
/// refusal on them here means the base and this reader have drifted apart.
///
/// # Errors
/// A [`Refusal`]: a constraint on a field of the record other than `value`,
/// or a trait this reader cannot take.
pub fn declaration_of(
    key: SettingKey,
    published: &PublishedSetting,
) -> Result<ContributedDeclaration, Refusal> {
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-2
    // An abstract type is a base for other types and describes no value a
    // setting could hold; a value type so marked is refused on a call for the
    // same reason. The marker is the document's own: a type derived from an
    // abstract one does not carry it.
    if published.content.get(ABSTRACT_MARKER) == Some(&Value::Bool(true)) {
        return Err((
            reason::NOT_A_VALUE_TYPE,
            format!("`{key}` is an abstract type and describes no value a setting could hold"),
        ));
    }
    // A setting is versioned by its major alone, `…<name>.vN~`. The GTS
    // grammar also admits a minor (`…<name>.v2.0~`), and the major of such a
    // key is read as 1, which would make it another revision of `v1` to the
    // reconcile. Refused by name instead.
    if !has_bare_major(&key) {
        return Err((
            reason::KEY_NOT_NAMESPACED,
            format!(
                "`{key}` versions the setting with more than a major: a setting type is \
                 named `…<name>.vN~`"
            ),
        ));
    }
    if let Some(stated) = constrained_record(&published.content) {
        return Err((
            reason::RECORD_FIELD_CONSTRAINED,
            format!(
                "`{key}` constrains {stated}: a setting type states its `{VALUE_PROPERTY}` and \
                 leaves the tenant and the subject of a value to the service"
            ),
        ));
    }
    let default_value = schema_default(&published.content);
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-2
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-3
    let traits = &published.effective_traits;
    let scope_class = match text(traits, "scope_class")?.as_deref() {
        Some("global") => ScopeClass::Global,
        Some("cascading") => ScopeClass::Cascading,
        Some("local") => ScopeClass::Local,
        Some(other) => {
            return Err(unknown(
                "scope_class",
                other,
                "`global`, `cascading`, `local`",
            ));
        }
        None => {
            return Err((
                reason::TRAITS_INVALID,
                format!("`{key}` states no `scope_class` trait"),
            ));
        }
    };
    let mode = match text(traits, "mode")?.as_deref() {
        None => None,
        Some("standard") => Some(SettingMode::Standard),
        Some("advanced") => Some(SettingMode::Advanced),
        Some(other) => return Err(unknown("mode", other, "`standard`, `advanced`")),
    };
    let data_classification = match text(traits, "data_classification")?.as_deref() {
        Some("public") => Some(ContributedClassification::Public),
        Some("pii") => Some(ContributedClassification::Pii),
        // Not declared as a classification of its own: the reconcile derives
        // `secret` from the type's traits, where the validator reads it.
        Some("secret") => None,
        Some(other) => {
            return Err(unknown(
                "data_classification",
                other,
                "`public`, `pii`, `secret`",
            ));
        }
        None => {
            return Err((
                reason::TRAITS_INVALID,
                format!("`{key}` states no `data_classification` trait"),
            ));
        }
    };
    // A secret has no default but the empty placeholder, and that is judged
    // on the document, not only on the default read off it: the document is
    // what the registry is handed, and a `default` on `value` itself would
    // hide one a field states from the reading above while the registry
    // still published it.
    if text(traits, "data_classification")?.as_deref() == Some("secret")
        && states_a_default_that_is_not_empty(&published.content)
    {
        return Err((
            reason::SECRET_DEFAULT_NOT_EMPTY,
            format!(
                "`{key}` is a secret and states a default that is not empty: the placeholder                  is an empty value of the type, and the credential is set as a value at a scope"
            ),
        ));
    }
    let domain_affinity = text(traits, "domain_affinity")?;
    let licence_feature = text(traits, "licence_feature")?;
    let requires_step_up = flag(traits, "requires_step_up")?;
    let anonymous_exposable = flag(traits, "anonymous_exposable")?;
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-3
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-4
    let label = |name: &str| {
        published
            .content
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let display_name = label("title");
    let description = label("description");
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-4
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-1
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-5
    Ok(ContributedDeclaration {
        value_type_id: key.to_string(),
        key,
        default_value,
        scope_class,
        mode,
        description,
        display_name,
        domain_affinity,
        licence_feature,
        data_classification,
        requires_step_up,
        anonymous_exposable,
    })
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-5
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-1
}

#[cfg(test)]
#[path = "published_tests.rs"]
mod published_tests;
