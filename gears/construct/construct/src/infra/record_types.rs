use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use construct_sdk::gts::{RECORD_BASE_TYPE, SUBJECT_REQUIRED_TRAIT, record_base_schema};
use jsonschema::error::ValidationErrorKind;
use jsonschema::{Draft, ValidationError, Validator};
use serde_json::{Map, Value};
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use types_registry_sdk::field::ValidationReason;
use types_registry_sdk::{
    EntityField, FieldSelection, GtsTypeId, LifecycleStatus, ReadOptions, TypeSchema,
    TypesRegistryApi, TypesRegistryApiExt, TypesRegistryError,
};

use crate::domain::error::{DomainError, is_retryable};
use crate::domain::record_intake::{
    Place, RecordTypes, Refusal, RefusalReason, SubjectTrait, TypeTraits,
};

/// How long one type lookup may take before it counts as the types registry
/// being unavailable.
pub const DEFAULT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// [`RecordTypes`] backed by the types registry's tenant API
/// ([`TypesRegistryApi`]), read through `ClientHub` as the caller that pushes
/// the record.
///
/// A record is checked in three steps: against the base envelope, which this
/// gear knows without the registry; then its type is looked up, must be
/// active, concrete and must derive from the base; then the record is checked
/// against that type's resolved schema, which includes the base. The first
/// broken rule is reported, with its place as a JSON pointer. A passing record
/// gets its type chain and each type's own trait values along it, with which
/// the domain checks the rules a generated schema cannot carry. A value from
/// the record is never repeated: the type is named only once the envelope has
/// accepted it as a well-formed type id.
///
/// The record's type and every type it derives from are read in one batch
/// that bypasses the client cache's freshness window (`fresh`): the subject
/// rule combines each type's own trait value, so the chain must come from one
/// read, never a cached parent with a newer child. A cached entry is
/// revalidated, not transferred again.
///
/// A type can be revised under its id, so a compiled schema is reused only
/// while the registry serves the same resolved schema.
///
/// @cpt-dod:cpt-cf-construct-dod-record-intake-types:p1
pub struct RegistryRecordTypes {
    hub: Arc<ClientHub>,
    envelope: Validator,
    lookup_timeout: Duration,
    compiled: Mutex<HashMap<String, Arc<Compiled>>>,
}

/// One type of a record's chain: its snapshot, and its authored document,
/// which holds its own flags and trait values.
pub(crate) struct Link {
    pub schema: TypeSchema,
    pub authored: Map<String, Value>,
}

impl Link {
    fn type_id(&self) -> &str {
        self.schema.type_id.as_ref()
    }

    /// The type's own `x-gts-traits`.
    fn own_traits(&self) -> Option<&Value> {
        self.authored.get("x-gts-traits")
    }
}

/// A type's resolved schema and its compiled validator.
struct Compiled {
    schema: Value,
    validator: Arc<Validator>,
}

impl RegistryRecordTypes {
    /// # Errors
    ///
    /// When the base schema the SDK generates does not compile, which is a
    /// defect in the SDK.
    pub fn new(hub: Arc<ClientHub>) -> anyhow::Result<Self> {
        Ok(Self {
            hub,
            envelope: compile(&record_base_schema())?,
            lookup_timeout: DEFAULT_LOOKUP_TIMEOUT,
            compiled: Mutex::new(HashMap::new()),
        })
    }

    /// Replace [`DEFAULT_LOOKUP_TIMEOUT`].
    #[must_use]
    pub fn with_lookup_timeout(mut self, lookup_timeout: Duration) -> Self {
        self.lookup_timeout = lookup_timeout;
        self
    }

    /// The type and the types it derives from, the type first and its root
    /// last, read as `ctx`; or why the record is refused.
    async fn lookup(&self, ctx: &SecurityContext, type_id: &str) -> Result<Vec<Link>, DomainError> {
        let Some(registry) = self.hub.try_get::<dyn TypesRegistryApi>() else {
            return Err(DomainError::Unavailable(
                "no types registry client in ClientHub".to_owned(),
            ));
        };
        let chain: Vec<GtsTypeId> = chain_of(type_id).map(GtsTypeId::new).collect();
        let options = ReadOptions::new()
            .with_projection(FieldSelection::with(&[
                EntityField::Content,
                EntityField::ResolvedSchema,
            ]))
            .with_fresh(true);
        let Ok(found) = tokio::time::timeout(
            self.lookup_timeout,
            registry.batch_get_type_schemas(ctx, &chain, options),
        )
        .await
        else {
            return Err(DomainError::Unavailable(format!(
                "types registry gave no answer within {:?}",
                self.lookup_timeout
            )));
        };
        let found = found.map_err(|err| registry_failure(type_id, &err))?;
        chain_from(type_id, &chain, found)
    }

    /// The compiled resolved schema of a type, compiled again when the
    /// registry serves another one.
    pub(crate) fn validator_for(&self, schema: &TypeSchema) -> Result<Arc<Validator>, DomainError> {
        let type_id = schema.type_id.as_ref();
        let resolved = schema.resolved_schema.as_ref().ok_or_else(|| {
            DomainError::internal(format!(
                "the types registry answered {type_id} without its resolved schema"
            ))
        })?;
        // The lock only hands out or swaps an entry: comparing, compiling and
        // dropping a schema happen outside it.
        let cached = self
            .compiled
            .lock()
            .ok()
            .and_then(|compiled| compiled.get(type_id).cloned());
        if let Some(entry) = cached.filter(|entry| entry.schema == *resolved) {
            return Ok(Arc::clone(&entry.validator));
        }
        let entry = Arc::new(Compiled {
            schema: resolved.clone(),
            validator: Arc::new(
                compile(resolved)
                    .map_err(|err| DomainError::internal(format!("{type_id}: {err}")))?,
            ),
        });
        let validator = Arc::clone(&entry.validator);
        let displaced = self
            .compiled
            .lock()
            .ok()
            .and_then(|mut compiled| compiled.insert(type_id.to_owned(), entry));
        drop(displaced);
        Ok(validator)
    }
}

/// The type id and the ids of the types it derives from, the type first and
/// its root last: each prefix of a chained GTS type id that ends a segment.
fn chain_of(type_id: &str) -> impl Iterator<Item = &str> {
    type_id
        .match_indices('~')
        .map(|(end, _)| &type_id[..=end])
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
}

/// The chain of `type_id` from the registry's answer for `chain`, the type
/// first: the type must be there and active, every type it derives from must
/// be there, and each must carry its authored document as an object.
pub(crate) fn chain_from(
    type_id: &str,
    chain: &[GtsTypeId],
    mut found: HashMap<GtsTypeId, Option<TypeSchema>>,
) -> Result<Vec<Link>, DomainError> {
    let mut links = Vec::with_capacity(chain.len());
    for (position, id) in chain.iter().enumerate() {
        let mut schema = match found.remove(id).flatten() {
            // A deleted type takes no new records.
            Some(schema) if position == 0 && schema.lifecycle_status != LifecycleStatus::Active => {
                return Err(unknown_type(type_id));
            }
            Some(schema) => schema,
            None if position == 0 => return Err(unknown_type(type_id)),
            None => {
                return Err(DomainError::internal(format!(
                    "the types registry has {type_id} but not the type {id} it derives from"
                )));
            }
        };
        let Some(Value::Object(authored)) = schema.content.take() else {
            return Err(DomainError::internal(format!(
                "the types registry answered {id} without its authored schema as an object"
            )));
        };
        links.push(Link { schema, authored });
    }
    Ok(links)
}

fn unknown_type(type_id: &str) -> DomainError {
    Refusal::new(
        RefusalReason::UnknownType,
        Some(type_id),
        Place::pointer("/type"),
        "the type is not registered",
    )
    .into()
}

/// A failed read of the type as the caller. A refusal of the caller is the
/// caller's answer, never an outage, and keeps none of the dependency's text;
/// a malformed type id refuses the record.
fn registry_failure(type_id: &str, err: &CanonicalError) -> DomainError {
    match err {
        // An absent type is a miss in the answer, never an error: a whole
        // read answered NotFound is a deployment fault, left to the fallback.
        CanonicalError::InvalidArgument { .. } if names_a_malformed_id(err) => {
            unknown_type(type_id)
        }
        CanonicalError::Unauthenticated { .. } => {
            DomainError::Unauthenticated("the types registry did not accept the caller".to_owned())
        }
        CanonicalError::PermissionDenied { .. } => DomainError::forbidden(format!(
            "the types registry refused the caller the type {type_id}"
        )),
        err if is_retryable(err) => {
            DomainError::Unavailable(format!("types registry unavailable: {}", describe(err)))
        }
        err => DomainError::internal(format!("types registry lookup failed: {}", describe(err))),
    }
}

/// Whether the registry rejected the read only for a malformed id: any other
/// rejected field is a fault of this request, never the record's.
fn names_a_malformed_id(err: &CanonicalError) -> bool {
    match TypesRegistryError::from(err.clone()) {
        TypesRegistryError::Validation { issues } => {
            !issues.is_empty()
                && issues
                    .iter()
                    .all(|issue| issue.reason == ValidationReason::InvalidGtsId)
        }
        _ => false,
    }
}

/// The error with its diagnostic, which holds the real cause of an internal
/// error; the message never reaches a caller.
fn describe(err: &CanonicalError) -> String {
    match err.diagnostic() {
        Some(diagnostic) => format!("{err}: {diagnostic}"),
        None => err.to_string(),
    }
}

fn compile(schema: &Value) -> anyhow::Result<Validator> {
    // Draft 7, as the schemas declare: a GTS id in `$id` defeats the draft
    // detection.
    jsonschema::options()
        .with_draft(Draft::Draft7)
        .build(schema)
        .map_err(|err| anyhow::anyhow!("record schema does not compile: {}", err.masked()))
}

/// Each type's own `subject_required` value, the record's type first and the
/// record base type last, from each type's id and its own `x-gts-traits`. A
/// value that is not a boolean is a defect in that type's definition: it is
/// logged with the type, and intake treats it as requiring a subject.
pub(crate) fn traits_of(chain: &[(&str, Option<&Value>)]) -> TypeTraits {
    let subject_chain = chain
        .iter()
        .map(|(type_id, traits)| {
            match traits.and_then(|traits| traits.get(SUBJECT_REQUIRED_TRAIT)) {
                None => SubjectTrait::Unset,
                Some(Value::Bool(true)) => SubjectTrait::On,
                Some(Value::Bool(false)) => SubjectTrait::Off,
                Some(_) => {
                    tracing::warn!(
                        type_id = %type_id,
                        trait_name = SUBJECT_REQUIRED_TRAIT,
                        "record type declares a trait that is not a boolean"
                    );
                    SubjectTrait::Malformed
                }
            }
        })
        .collect();
    let type_chain = chain
        .iter()
        .map(|(type_id, _)| (*type_id).to_owned())
        .collect();
    TypeTraits {
        type_chain,
        subject_chain,
    }
}

/// The first rule the record breaks, if any.
fn first_violation(
    validator: &Validator,
    record: &Value,
    type_id: Option<&str>,
) -> Result<(), DomainError> {
    match validator.iter_errors(record).next() {
        None => Ok(()),
        Some(err) => Err(violation(&err, type_id).into()),
    }
}

/// One member name as a JSON pointer token (RFC 6901): `~` becomes `~0`, then
/// `/` becomes `~1`, so a name with either still points at itself.
fn pointer_token(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

/// A refusal for one schema error: the place is the instance path, narrowed to
/// the member for a missing or an unexpected property, and the rule is the
/// keyword that failed.
fn violation(err: &ValidationError<'_>, type_id: Option<&str>) -> Refusal {
    let mut pointer = err.instance_path().to_string();
    match err.kind() {
        ValidationErrorKind::Required { property } => {
            if let Some(name) = property.as_str() {
                pointer = format!("{pointer}/{}", pointer_token(name));
            }
        }
        ValidationErrorKind::AdditionalProperties { unexpected } => {
            if let Some(name) = unexpected.first() {
                pointer = format!("{pointer}/{}", pointer_token(name));
            }
        }
        _ => {}
    }
    let place = if pointer.is_empty() {
        Place::Whole
    } else {
        Place::Pointer(pointer)
    };
    let schema_path = err.schema_path().to_string();
    let rule = schema_path.rsplit('/').next().unwrap_or_default();
    Refusal::new(RefusalReason::SchemaViolation, type_id, place, rule)
}

#[async_trait]
impl RecordTypes for RegistryRecordTypes {
    async fn check(
        &self,
        ctx: &SecurityContext,
        record: &Value,
    ) -> Result<TypeTraits, DomainError> {
        // @cpt-begin:cpt-cf-construct-algo-record-intake-check-record:p1:inst-check-base
        // The type is not named: it may be the very member that is broken.
        first_violation(&self.envelope, record, None)?;
        // The base schema requires `type` as a well-formed type id.
        let type_id = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // @cpt-end:cpt-cf-construct-algo-record-intake-check-record:p1:inst-check-base

        // @cpt-begin:cpt-cf-construct-algo-record-intake-check-record:p1:inst-check-lookup
        let chain = self.lookup(ctx, type_id).await?;
        let Some(leaf) = chain.first() else {
            return Err(unknown_type(type_id));
        };
        // @cpt-end:cpt-cf-construct-algo-record-intake-check-record:p1:inst-check-lookup

        // @cpt-begin:cpt-cf-construct-algo-record-intake-check-record:p1:inst-check-derives
        if leaf.authored.get("x-gts-abstract") == Some(&Value::Bool(true)) {
            return Err(Refusal::new(
                RefusalReason::AbstractType,
                Some(type_id),
                Place::pointer("/type"),
                "the type is abstract",
            )
            .into());
        }
        let derives = chain
            .iter()
            .skip(1)
            .any(|ancestor| ancestor.type_id() == RECORD_BASE_TYPE);
        if !derives {
            return Err(Refusal::new(
                RefusalReason::NotARecordType,
                Some(type_id),
                Place::pointer("/type"),
                "the type does not derive from the record base type",
            )
            .into());
        }
        // @cpt-end:cpt-cf-construct-algo-record-intake-check-record:p1:inst-check-derives

        // @cpt-begin:cpt-cf-construct-algo-record-intake-check-record:p1:inst-check-schema
        let validator = self.validator_for(&leaf.schema)?;
        first_violation(&validator, record, Some(type_id))?;
        // @cpt-end:cpt-cf-construct-algo-record-intake-check-record:p1:inst-check-schema

        let own: Vec<(&str, Option<&Value>)> = chain
            .iter()
            .map(|link| (link.type_id(), link.own_traits()))
            .collect();
        Ok(traits_of(&own))
    }
}
