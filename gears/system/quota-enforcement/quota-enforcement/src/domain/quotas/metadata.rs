//! Quota metadata validation (`cpt-cf-quota-enforcement-algo-quota-metadata-validation`,
//! ADR-0013): the metadata of a Quota holds its conditions over the `metadata`
//! of the request's metric object, checked against the metric type.

use std::collections::BTreeMap;

use gts::{GtsTypeId, ResolvedType};
use quota_enforcement_sdk::QuotaMetadataViolation;
use serde_json::{Map, Value};

use crate::domain::catalog::ServedMetric;
use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{QeMetrics, ValidationReason, ValidationSurface};
use crate::domain::tokens;

const LOG_TARGET: &str = "qe.quotas";

/// The property types a condition may name.
const SCALARS: [&str; 3] = ["string", "integer", "boolean"];

/// Check `metadata` of a Quota on the metric `served`: the size limit, then
/// each condition against the metric type's `metadata` schema.
///
/// # Errors
///
/// - [`DomainError::InvalidArgument`] with `METADATA_TOO_LARGE`.
/// - [`DomainError::QuotaMetadataRejected`] with one violation per condition
///   that does not fit.
pub fn check(
    metrics: &dyn QeMetrics,
    served: &ServedMetric,
    metadata: &Map<String, Value>,
    max_bytes: usize,
) -> Result<(), DomainError> {
    // @cpt-begin:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-size-if
    // @cpt-begin:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-size
    let encoded = serde_json::to_vec(metadata)
        .map_err(|e| DomainError::Internal(format!("metadata does not serialize: {e}")))?;
    if encoded.len() > max_bytes {
        tracing::warn!(
            target: LOG_TARGET,
            size = encoded.len(),
            limit = max_bytes,
            "quota metadata exceeds the configured size limit"
        );
        return Err(DomainError::InvalidArgument {
            field: "metadata",
            reason: tokens::METADATA_TOO_LARGE,
        });
    }
    // @cpt-end:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-size
    // @cpt-end:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-size-if

    // @cpt-begin:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-conditions
    let violations = violations(served.id().as_gts(), served.schema(), metadata);
    // @cpt-end:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-conditions

    // @cpt-begin:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-rejected-if
    if violations.is_empty() {
        // @cpt-begin:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-pii
        // @cpt-begin:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-return
        return Ok(());
        // @cpt-end:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-return
        // @cpt-end:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-pii
    }
    // @cpt-begin:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-rejected
    metrics.record_contract_validation_failure(
        ValidationSurface::QuotaWrite,
        ValidationReason::SchemaViolation,
    );
    tracing::warn!(
        target: LOG_TARGET,
        metric = %served.id(),
        violations = violations.len(),
        "a condition of the quota metadata does not fit the metric type"
    );
    Err(DomainError::QuotaMetadataRejected { violations })
    // @cpt-end:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-rejected
    // @cpt-end:cpt-cf-quota-enforcement-algo-quota-metadata-validation:p1:inst-qmd-rejected-if
}

/// What is wrong with each condition of `metadata` under the resolved `schema`
/// of the metric type `metric`, in key order.
pub(super) fn violations(
    metric: &GtsTypeId,
    schema: &Value,
    metadata: &Map<String, Value>,
) -> Vec<QuotaMetadataViolation> {
    let mut declared = BTreeMap::new();
    metadata_properties(schema, &mut declared);
    let mut conditions: Vec<_> = metadata.iter().collect();
    conditions.sort_unstable_by_key(|(name, _)| *name);
    conditions
        .into_iter()
        .filter_map(|(name, condition)| {
            let declarations = declared.get(name.as_str()).map(Vec::as_slice);
            let reason = reason(metric, schema, declarations, condition)?;
            Some(QuotaMetadataViolation {
                path: format!("/{}", name.replace('~', "~0").replace('/', "~1")),
                reason: reason.to_owned(),
            })
        })
        .collect()
}

/// Why `condition` does not fit the property, if it does not. `declarations`
/// are the schemas the metric type gives the property, one per `allOf` part
/// that declares it; a value fits when every one of them admits it.
fn reason(
    metric: &GtsTypeId,
    schema: &Value,
    declarations: Option<&[&Value]>,
    condition: &Value,
) -> Option<&'static str> {
    let Some(declarations) = declarations else {
        return Some("the metric type declares no such metadata property");
    };
    let Some(kind) = declarations
        .iter()
        .find_map(|declared| declared.get("type"))
        .and_then(Value::as_str)
        .filter(|kind| SCALARS.contains(kind))
    else {
        return Some("a condition names only a string, integer, or boolean property");
    };
    // The compiler that checks a request, so a condition and the request it
    // is matched against obey the same rules: formats and GTS references too.
    // ponytail: one compile per condition; keep the validators of a metric
    // across its condition sets if the gauge pass shows up in a profile.
    let mut property = Map::new();
    let shared: &[&str] = if declarations.iter().any(|&declared| refers(declared)) {
        &["$schema", "$defs", "definitions"]
    } else {
        &["$schema"]
    };
    for &shared in shared {
        if let Some(value) = schema.get(shared) {
            property.insert(shared.to_owned(), value.clone());
        }
    }
    let parts = declarations.iter().map(|&declared| declared.clone());
    property.insert("allOf".to_owned(), parts.collect());
    let Ok(validator) = (ResolvedType {
        id: metric.clone(),
        is_abstract: false,
        is_final: false,
        schema: Value::Object(property),
        effective_traits: Value::Null,
        effective_traits_schema: Value::Null,
    })
    .compile_payload_validator() else {
        return Some("the property's schema cannot be checked on its own");
    };
    let fits = |value: &Value| {
        // JSON Schema takes `5.0` for an integer; a condition does not.
        let typed = match kind {
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            _ => value.is_boolean(),
        };
        typed && validator.is_valid(value)
    };
    match condition {
        Value::Array(values) if values.is_empty() => Some("a list of values is empty"),
        Value::Array(values) if values.iter().all(fits) => None,
        Value::Array(_) => Some("a value does not fit the property's schema"),
        value if fits(value) => None,
        _ => Some("the value does not fit the property's schema"),
    }
}

/// Whether `schema` holds a reference, which needs the definitions of the
/// type beside it.
fn refers(schema: &Value) -> bool {
    match schema {
        Value::Object(members) => members.contains_key("$ref") || members.values().any(refers),
        Value::Array(items) => items.iter().any(refers),
        _ => false,
    }
}

/// Every declaration of a property, by property name.
type Declared<'a> = BTreeMap<&'a str, Vec<&'a Value>>;

/// Collect the properties of `metadata` that `schema` declares, through every
/// `allOf` part, at the root and inside `metadata` alike.
fn metadata_properties<'a>(schema: &'a Value, into: &mut Declared<'a>) {
    if let Some(metadata) = schema.pointer("/properties/metadata") {
        object_properties(metadata, into);
    }
    for part in schema
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        metadata_properties(part, into);
    }
}

fn object_properties<'a>(schema: &'a Value, into: &mut Declared<'a>) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, declared) in properties {
            into.entry(name).or_default().push(declared);
        }
    }
    for part in schema
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        object_properties(part, into);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "metadata_tests.rs"]
mod metadata_tests;
