//! Marks a field of a Rust type with its class.
//!
//! **A mark hides nothing by itself.** Use [`PiiString`](crate::PiiString),
//! [`SecretString`](crate::SecretString), [`Pii`](crate::Pii), and
//! [`Secret`](crate::Secret), which hide themselves and bring their class. There is
//! no mark for a secret for this reason. A mark is for [`opaque`] values, and for a
//! personal field whose type cannot change.
//!
//! The functions are `schemars` transforms, so a misspelled class is a compile
//! error.
//!
//! If the type of the field has a class of its own, the stricter one counts.
//!
//! A mark on a field with `#[serde(flatten)]` has no effect, because `schemars`
//! drops it. Mark the fields of the inner type, or the inner type itself. The
//! class of a flattened type counts for the whole outer object.
//!
//! The mark of a value that can be an object is written twice: as a keyword of
//! the schema, and in its `allOf`, where it survives flattening.
//!
//! ```
//! use toolkit_data_classification::classify;
//!
//! #[derive(schemars::JsonSchema)]
//! #[allow(dead_code)]
//! struct Recipient {
//!     #[schemars(transform = classify::pii)]
//!     email: String,
//!     #[schemars(transform = classify::public)]
//!     role: String,
//! }
//! ```
//!
//! ```compile_fail
//! use toolkit_data_classification::classify;
//!
//! #[derive(schemars::JsonSchema)]
//! struct Recipient {
//!     #[schemars(transform = classify::pi)]
//!     email: String,
//! }
//! ```

use schemars::Schema;
use serde_json::{Value, json};

use crate::{DataClass, KEYWORD, Mark, OPAQUE, parse_mark};

/// Every reader of the object may see the field.
pub fn public(schema: &mut Schema) {
    mark_class(schema, DataClass::Public);
}

/// The field is personal data, **but nothing hides it**: `{:?}` and `Serialize`
/// still write the value, and only [`Redacted`](crate::Redacted) and
/// [`SchemaClassification`](crate::SchemaClassification) use the mark.
///
/// Use the types [`PiiString`](crate::PiiString) and [`Pii`](crate::Pii) instead.
/// This function is for a field whose type you cannot change yet, in a public struct
/// until its next breaking version. In `overrides(...)` of a derived GTS type, it is an
/// alternative to `PiiString`, with the same JSON Schema.
pub fn pii(schema: &mut Schema) {
    mark_class(schema, DataClass::Pii);
}

/// Adds a class to the schema of a field or of a type.
pub(crate) fn mark_class(schema: &mut Schema, class: DataClass) {
    mark(schema, json!(class.as_str()));
}

/// The structure of the field is not in the schema, but some parts of it are
/// known to be personal. `pii_pointers` are JSON Pointers relative to the field.
/// In a list, a pointer without an index applies to every element.
///
/// Put the list into a constant. `#[schemars(transform = classify::opaque(&["/a"]))]`
/// compiles only in a crate where some other macro enables the feature `full` of `syn`.
///
/// ```
/// use toolkit_data_classification::classify;
///
/// const PERSONAL_PARTS: &[&str] = &["/user/email"];
///
/// #[derive(schemars::JsonSchema)]
/// #[allow(dead_code)]
/// struct Mail {
///     #[schemars(transform = classify::opaque(PERSONAL_PARTS))]
///     provider_response: serde_json::Value,
/// }
/// ```
///
/// Everything else in the field is public. Use [`pii`] when it is not known what
/// the field can contain.
pub fn opaque<'a>(pii_pointers: &'a [&'a str]) -> impl FnMut(&mut Schema) + 'a {
    move |schema| mark(schema, json!({ "class": OPAQUE, "pii": pii_pointers }))
}

fn mark(schema: &mut Schema, mark: Value) {
    // Tools that replace a `$ref` with its target lose what stands next to it.
    if let Some(target) = schema.remove("$ref") {
        push_all_of(schema, json!({ "$ref": target }));
    }
    // The schema of an inlined type brings its own mark.
    let mark = match schema.get(KEYWORD) {
        Some(existing) => stricter(existing, &mark),
        None => mark,
    };
    // If this type is flattened next to another one with a class, `schemars`
    // keeps only the keyword of the first type, but the `allOf` of both.
    if can_be_flattened(schema) && mark != json!(DataClass::Public) {
        push_all_of(schema, json!({ KEYWORD: mark }));
    }
    schema.insert(KEYWORD.to_owned(), mark);
}

/// Whether the value can be an object: `serde` can flatten nothing else.
fn can_be_flattened(schema: &Schema) -> bool {
    match schema.get("type") {
        None => true,
        Some(Value::Array(types)) => types.iter().any(|name| name == "object"),
        Some(name) => name == "object",
    }
}

fn push_all_of(schema: &mut Schema, entry: Value) {
    match schema.get_mut("allOf").and_then(Value::as_array_mut) {
        Some(all_of) => all_of.push(entry),
        None => {
            schema.insert("allOf".to_owned(), json!([entry]));
        }
    }
}

/// One mark that hides whatever `a` or `b` hides.
fn stricter(a: &Value, b: &Value) -> Value {
    match (parse_mark(a), parse_mark(b)) {
        // An unknown mark counts as `secret` and stays visible to `inspect`.
        (Err(_), _) | (Ok(Mark::Opaque(_)), Ok(Mark::Class(DataClass::Public))) => a.clone(),
        (_, Err(_)) | (Ok(Mark::Class(DataClass::Public)), Ok(Mark::Opaque(_))) => b.clone(),
        (Ok(Mark::Class(class_a)), Ok(Mark::Class(class_b))) => json!(class_a.max(class_b)),
        (Ok(Mark::Opaque(mut paths)), Ok(Mark::Opaque(more))) => {
            paths.extend(more);
            json!({ "class": OPAQUE, "pii": paths })
        }
        (Ok(Mark::Class(class)), Ok(Mark::Opaque(_)))
        | (Ok(Mark::Opaque(_)), Ok(Mark::Class(class))) => json!(class),
    }
}
