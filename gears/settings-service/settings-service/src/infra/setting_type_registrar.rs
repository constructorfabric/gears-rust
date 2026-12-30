// @cpt-dod:cpt-cf-settings-service-dod-module-contributions-type:p1
//! Registration of a setting's own type in the types registry.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use gts::GtsId;
use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::SETTING_TYPE_BASE;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::ext::POLL_INTERVAL_INITIAL;
use types_registry_sdk::precondition::PolicyParameter;
use types_registry_sdk::{
    AdmissionFailure, AdmissionFailureReason, EntityField, FieldSelection, GtsTypeId,
    IdempotencyKey, LifecycleStatus, Origin, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
    PublisherContext, ReadOptions, RegisterEntitiesRequest, RegisterItem, RegistrationOutcome,
    TypesRegistryError,
};

use crate::domain::contribution::SettingTypeRegistrar;
use crate::domain::error::DomainError;
use crate::domain::validation::ValueTypeRefusal;
use crate::field;
use crate::infra::registry_types::{TYPES_REGISTRY, client, refusal_text};
use crate::log_text::LogSafe;

/// The schema of a concrete setting type.
///
/// Derived from the abstract `setting_type` base through `allOf`, with the
/// open `payload` of the base narrowed to the value type the declaration
/// names. It carries **no** `default`: the Schema Default lives in the
/// declaration's `default_value` alone, and registration must not give it a
/// second home.
#[must_use]
pub fn setting_type_schema(key: &SettingKey, value_type_id: &str) -> Value {
    json!({
        "$id": format!("gts://{key}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": format!(
            "Setting `{}` in category `{}`; values conform to `{value_type_id}`.",
            key.leaf_slug(),
            key.category_slug()
        ),
        "allOf": [{ "$ref": format!("gts://{SETTING_TYPE_BASE}") }],
        "properties": {
            "payload": { "$ref": format!("gts://{value_type_id}") }
        },
        "required": ["payload"]
    })
}

/// How long one registration may take, every read, submission and poll of it
/// together, before it counts as an outage.
///
/// A registration runs inside the transaction that inserts the declaration, so
/// that no row exists without its type; the bound is what keeps an unanswering
/// registry from holding that transaction's locks.
pub const DEFAULT_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(10);

/// [`SettingTypeRegistrar`] over the types registry's platform contract.
///
/// The type is written by compare-and-swap, never by a plain reconciliation
/// that would replace whatever document it finds: a type registered for the
/// key with another value type is a conflict, whether it was there before or
/// another writer put it there in between.
pub struct TypesRegistryRegistrar {
    hub: Arc<ClientHub>,
    timeout: Duration,
}

/// The type the registry holds under a setting's key.
struct Held {
    content: Value,
    /// The version an update of it is conditioned on.
    resource_version: u64,
}

/// What came of one conditional write.
enum Written {
    /// The registry holds the document that was submitted.
    Admitted,
    /// Another writer got there first: what is held has to be read again.
    Raced,
}

impl TypesRegistryRegistrar {
    /// Register through the registry client this hub holds.
    #[must_use]
    pub const fn new(hub: Arc<ClientHub>) -> Self {
        Self {
            hub,
            timeout: DEFAULT_REGISTRATION_TIMEOUT,
        }
    }

    /// Replace [`DEFAULT_REGISTRATION_TIMEOUT`].
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Read what is held, compare, and write under the condition that it has
    /// not changed, until the registry holds the type or refuses it. A lost
    /// race goes back to the read, so what won it is compared like any other.
    async fn converge(
        &self,
        key: &SettingKey,
        value_type_id: &str,
        deadline: Instant,
    ) -> Result<(), DomainError> {
        let api = client::<dyn PlatformTypesRegistryApi>(&self.hub)?;
        let id = GtsId::try_new(key.as_str()).map_err(|e| DomainError::Internal {
            diagnostic: format!("setting key `{key}` is not a GTS id: {e}"),
        })?;
        let schema = setting_type_schema(key, value_type_id);
        loop {
            let held = held(&*api, key).await?;
            if let Some(held) = &held {
                same_value_type(key, value_type_id, &held.content)?;
                if held.content == schema {
                    return Ok(());
                }
            }
            let item = RegisterItem {
                gts_id: id.clone(),
                content: schema.clone(),
                expected_resource_version: held.map(|held| held.resource_version),
                skip_compatibility_check: false,
            };
            match write(&*api, key, value_type_id, item, deadline).await? {
                Written::Admitted => return Ok(()),
                Written::Raced => tokio::time::sleep(POLL_INTERVAL_INITIAL).await,
            }
        }
    }
}

#[async_trait]
impl SettingTypeRegistrar for TypesRegistryRegistrar {
    async fn register_setting_type(
        &self,
        key: &SettingKey,
        value_type_id: &str,
    ) -> Result<(), DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-type:p1:inst-mc-type-1
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-type:p1:inst-mc-type-2
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-type:p1:inst-mc-type-3
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-type:p1:inst-mc-type-4
        let deadline = Instant::now() + self.timeout;
        match tokio::time::timeout_at(deadline, self.converge(key, value_type_id, deadline)).await {
            Ok(outcome) => outcome,
            Err(_) => Err(unavailable(
                key,
                format!("not registered within {:?}", self.timeout),
            )),
        }
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-type:p1:inst-mc-type-4
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-type:p1:inst-mc-type-3
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-type:p1:inst-mc-type-2
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-type:p1:inst-mc-type-1
    }
}

fn unavailable(key: &SettingKey, err: impl std::fmt::Display) -> DomainError {
    DomainError::dependency_unavailable(
        TYPES_REGISTRY,
        &format!("register the setting type `{key}`"),
        err,
    )
}

fn internal(diagnostic: String) -> DomainError {
    DomainError::Internal { diagnostic }
}

/// The type registered under `key`, or `None` when there is none.
///
/// A deleted type cannot be registered again under its id, so a key whose type
/// was deleted is refused for good.
async fn held(
    api: &dyn PlatformTypesRegistryApi,
    key: &SettingKey,
) -> Result<Option<Held>, DomainError> {
    let type_id = GtsTypeId::new(key.as_str());
    let options = ReadOptions::new()
        .with_projection(FieldSelection::with(&[
            EntityField::Content,
            EntityField::Origin,
        ]))
        .with_fresh(true);
    let read = PlatformTypesRegistryApiExt::get_type_schema(
        api,
        &PlatformSecurityContext::outbound_marker(),
        &type_id,
        options,
    )
    .await;
    let schema = match read {
        Ok(schema) => schema,
        Err(CanonicalError::NotFound { .. }) => return Ok(None),
        Err(err) => return Err(unavailable(key, err)),
    };
    if schema.lifecycle_status != LifecycleStatus::Active {
        return Err(deleted(key));
    }
    let (Some(content), Some(origin)) = (schema.content, schema.origin) else {
        return Err(internal(format!(
            "the types registry answered `{key}` without its content or its origin"
        )));
    };
    match origin {
        Origin::Managed {
            resource_version, ..
        } => Ok(Some(Held {
            content,
            resource_version,
        })),
        other => Err(internal(format!(
            "the types registry holds `{key}` outside its managed store: {other:?}"
        ))),
    }
}

/// The type held for `key` has to narrow its payload to `value_type_id`.
///
/// One that names another value type would leave the registered type identity
/// and the declaration's value shape disagreeing with no sign — a partial
/// failure retried under a changed contribution does exactly that — so it is a
/// conflict carrying both sides, and the held type is left as it is.
fn same_value_type(key: &SettingKey, value_type_id: &str, held: &Value) -> Result<(), DomainError> {
    let wanted = format!("gts://{value_type_id}");
    let registered = held
        .pointer("/properties/payload/$ref")
        .and_then(Value::as_str);
    if registered == Some(wanted.as_str()) {
        return Ok(());
    }
    Err(DomainError::Conflict {
        detail: format!(
            "the type registered for `{key}` narrows its payload to `{}`, not to `{wanted}`; \
             the declaration's value type and its registered type would disagree",
            registered.unwrap_or("nothing")
        ),
    })
}

/// The deployment's registration policy admits no new type of this vendor among
/// the settings. A decision of the operator, not a state that passes: the
/// request is refused for the vendor it names, and what the registry said of
/// the policy goes to the log, where the operator reads it.
fn vendor_not_admitted(
    key: &SettingKey,
    parameter: &PolicyParameter,
    region: &str,
    detail: &str,
) -> DomainError {
    tracing::warn!(
        key = %key,
        parameter = %parameter,
        region = %LogSafe(region),
        reason = %LogSafe(detail),
        "the types registry's registration policy refused a setting type"
    );
    DomainError::Validation {
        field: "vendor".to_owned(),
        code: field::VENDOR_NOT_ADMITTED,
        message: format!(
            "this deployment registers no new setting under `{key}`: the types registry's \
             `registration_policy` has to allow its vendor for \
             `{SETTING_TYPE_BASE}<vendor>.*`"
        ),
    }
}

fn deleted(key: &SettingKey) -> DomainError {
    DomainError::SettingTypeDeleted {
        detail: format!(
            "the type registered for `{key}` was deleted from the types registry; a deleted type \
             is not registered again, so the setting needs another key or a new major"
        ),
    }
}

/// The setting type is stable and its value type is at major 0, which the
/// registry lets no stable type refer to. The rule is the registry's, so it is
/// told from its answer and not judged here ahead of it.
fn unstable_value_type(key: &SettingKey, value_type_id: &str) -> DomainError {
    ValueTypeRefusal::Unsupported(format!(
        "`{value_type_id}` is at major 0, and the types registry lets no stable type refer to \
         one: `{key}` needs a value type at major 1 or above"
    ))
    .into()
}

/// Submit one conditional write and wait for what the registry decides.
async fn write(
    api: &dyn PlatformTypesRegistryApi,
    key: &SettingKey,
    value_type_id: &str,
    item: RegisterItem,
    deadline: Instant,
) -> Result<Written, DomainError> {
    let version = env!("CARGO_PKG_VERSION");
    let request = RegisterEntitiesRequest {
        items: vec![item],
        dry_run: false,
        publisher: PublisherContext {
            name: crate::gear::SettingsService::MODULE_NAME.to_owned(),
            version: version.parse().map_err(|e| {
                internal(format!(
                    "the crate version `{version}` is not a version: {e}"
                ))
            })?,
        },
    };
    let operation = api
        .register_entities_and_await(
            &PlatformSecurityContext::outbound_marker(),
            IdempotencyKey::generate(),
            request,
            deadline.saturating_duration_since(Instant::now()),
            &CancellationToken::new(),
        )
        .await
        .map_err(|err| match err {
            // The document or the request itself: the same submission would be
            // refused again.
            CanonicalError::InvalidArgument { .. } => internal(format!(
                "the types registry refused `{key}`: {}",
                refusal_text(&err)
            )),
            err => match TypesRegistryError::from(err.clone()) {
                TypesRegistryError::PolicyRefused {
                    parameter,
                    region,
                    detail,
                    ..
                } => vendor_not_admitted(key, &parameter, &region, &detail),
                _ => unavailable(key, err),
            },
        })?;
    // One item went out, and the SDK answers with exactly the items submitted.
    match operation.items.into_iter().next().map(|item| item.outcome) {
        Some(RegistrationOutcome::Succeeded { .. } | RegistrationOutcome::Unchanged { .. }) => {
            Ok(Written::Admitted)
        }
        Some(RegistrationOutcome::Failed { error }) => not_admitted(key, value_type_id, &error),
        other => Err(internal(format!(
            "the types registry left the registration of `{key}` undecided: {other:?}"
        ))),
    }
}

/// What a refused registration means for the declaration.
fn not_admitted(
    key: &SettingKey,
    value_type_id: &str,
    error: &CanonicalError,
) -> Result<Written, DomainError> {
    use AdmissionFailureReason as Reason;
    match AdmissionFailure::from_canonical(error).map(|failure| failure.reason) {
        Some(
            Reason::AlreadyExists | Reason::PreconditionFailed | Reason::RevalidationExhausted,
        ) => Ok(Written::Raced),
        Some(Reason::EntityDeleted) => Err(deleted(key)),
        Some(Reason::StableRefsMajorZero) => Err(unstable_value_type(key, value_type_id)),
        // The registry failed, not the document: nothing was decided on it.
        Some(Reason::SystemFailure) => Err(unavailable(key, error)),
        // The base is published before this gear's init and the value type was
        // read a moment ago; the absence of either is a state of the registry
        // that may pass, not a fault of the declaration.
        Some(Reason::DependencyNotFound | Reason::DependencyDeleted) => {
            Err(DomainError::dependency_unavailable(
                TYPES_REGISTRY,
                &format!(
                    "register `{key}`: the `{SETTING_TYPE_BASE}` base or the value type is not \
                     registered"
                ),
                error,
            ))
        }
        _ => Err(internal(format!(
            "the types registry refused `{key}`: {error}"
        ))),
    }
}

#[cfg(test)]
#[path = "setting_type_registrar_tests.rs"]
mod setting_type_registrar_tests;
