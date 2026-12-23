//! JSON samples built from the schemas of an `OpenAPI` document.

use serde_json::{Map, Value, json};

/// Optional properties are left out below this depth, so recursive schemas end.
const MAX_OPTIONAL_DEPTH: usize = 6;

/// Every sampled id.
pub const UUID: &str = "7f1f5a0e-3a52-4a67-9d1c-0c2f6c8f1a11";

/// A type id, which plain strings and GTS-typed ones both accept.
pub const TEXT: &str = "gts.cf.core.lic.res.v1~cf.core.lic.sample.v1~";

/// Samples a document's schemas. `overrides` replaces the sample of a named
/// component whose schema does not say what its decoder accepts.
pub struct Sampler<'a> {
    /// The whole document, to follow references.
    pub document: &'a Value,
    /// Component names and their samples.
    pub overrides: &'a [(&'static str, Value)],
}

impl Sampler<'_> {
    /// A value that `schema` accepts.
    pub fn sample(&self, schema: &Value) -> Value {
        self.at(schema, 0)
    }

    fn at(&self, schema: &Value, depth: usize) -> Value {
        if let Some(reference) = schema["$ref"].as_str() {
            let name = reference.rsplit('/').next().unwrap();
            if let Some((_, sample)) = self.overrides.iter().find(|(n, _)| *n == name) {
                return sample.clone();
            }
            let component = &self.document["components"]["schemas"][name];
            assert!(!component.is_null(), "no component `{name}`");
            return self.at(component, depth);
        }
        if let Some(value) = schema.get("const") {
            return value.clone();
        }
        if let Some(values) = schema["enum"].as_array() {
            return values[0].clone();
        }
        for key in ["oneOf", "anyOf"] {
            if let Some(variants) = schema[key].as_array() {
                let variant = variants.iter().find(|v| v["type"] != "null").unwrap();
                return self.merged(self.at(variant, depth), schema, depth);
            }
        }
        if let Some(parts) = schema["allOf"].as_array() {
            let mut merged = Map::new();
            for part in parts {
                match self.at(part, depth) {
                    Value::Object(fields) => merged.extend(fields),
                    other => return other,
                }
            }
            return self.merged(Value::Object(merged), schema, depth);
        }
        self.typed(schema, depth)
    }

    /// `sample` plus the properties that `schema` declares beside `oneOf` or
    /// `allOf`.
    fn merged(&self, sample: Value, schema: &Value, depth: usize) -> Value {
        match sample {
            Value::Object(mut fields) if schema["properties"].is_object() => {
                fields.extend(self.object(schema, depth));
                Value::Object(fields)
            }
            other => other,
        }
    }

    fn typed(&self, schema: &Value, depth: usize) -> Value {
        let kind = match &schema["type"] {
            Value::Array(kinds) => kinds.iter().find(|k| *k != "null").unwrap(),
            kind => kind,
        };
        match kind.as_str() {
            Some("string") => json!(match schema["format"].as_str() {
                Some("uuid") => UUID,
                Some("date-time") => "2030-01-02T03:04:05Z",
                Some("date") => "2030-01-02",
                _ => TEXT,
            }),
            Some("integer") => json!(schema["minimum"].as_i64().unwrap_or(1).max(1)),
            Some("number") => json!(1.5),
            Some("boolean") => json!(true),
            Some("array") => json!([self.at(&schema["items"], depth + 1)]),
            Some("null") => Value::Null,
            _ => Value::Object(self.object(schema, depth)),
        }
    }

    fn object(&self, schema: &Value, depth: usize) -> Map<String, Value> {
        let required = schema["required"].as_array();
        schema["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(name, _)| {
                depth < MAX_OPTIONAL_DEPTH
                    || required.is_some_and(|r| r.iter().any(|field| field == *name))
            })
            .map(|(name, property)| (name.clone(), self.at(property, depth + 1)))
            .collect()
    }
}
