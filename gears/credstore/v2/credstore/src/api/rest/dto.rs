// Updated: 2026-10-06 by Constructor Tech
//! REST DTOs for the credstore module (ADR-0004: the credential surface).

use crate::domain::error::DomainError;
use credstore_sdk::{
    Credential, CredentialStatus, Fallback, InheritanceStatus, SecretListItem, SecretValue,
    SharingMode,
};

/// Sharing mode for the REST transport layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[toolkit_macros::api_dto(response, request)]
pub enum SharingModeDto {
    /// Only the owner can access the credential.
    Private,
    /// Any actor inside the owning tenant can access the credential.
    #[default]
    Tenant,
    /// Descendant tenants can inherit the credential.
    Shared,
}

impl From<SharingMode> for SharingModeDto {
    fn from(value: SharingMode) -> Self {
        match value {
            SharingMode::Private => Self::Private,
            SharingMode::Tenant => Self::Tenant,
            SharingMode::Shared => Self::Shared,
        }
    }
}

impl From<SharingModeDto> for SharingMode {
    fn from(value: SharingModeDto) -> Self {
        match value {
            SharingModeDto::Private => Self::Private,
            SharingModeDto::Tenant => Self::Tenant,
            SharingModeDto::Shared => Self::Shared,
        }
    }
}

/// Suppression policy for the REST transport layer (ADR-0004, "Suppression").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[toolkit_macros::api_dto(response, request)]
pub enum FallbackDto {
    /// Resolution keeps walking up the tenant chain past this row.
    #[default]
    Inherit,
    /// This row blocks resolution outright when it is the nearest candidate.
    None,
}

impl From<Fallback> for FallbackDto {
    fn from(value: Fallback) -> Self {
        match value {
            Fallback::Inherit => Self::Inherit,
            Fallback::None => Self::None,
        }
    }
}

impl From<FallbackDto> for Fallback {
    fn from(value: FallbackDto) -> Self {
        match value {
            FallbackDto::Inherit => Self::Inherit,
            FallbackDto::None => Self::None,
        }
    }
}

/// The caller's own-row status for the REST transport layer (ADR-0004, "Read
/// actions follow the projection").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[toolkit_macros::api_dto(response)]
pub enum CredentialStatusDto {
    /// The caller's tenant holds no row under the reference at all.
    None,
    /// The caller's own row exists but carries no value.
    Declared,
    /// The caller's own row exists and carries a value.
    Active,
    /// The caller's own row is `active` but its `expires_at` has passed; its
    /// secret is not served until the record is renewed.
    Expired,
}

/// The SDK reports "no own row" as the absence of
/// [`Credential::own`](credstore_sdk::Credential::own); on the wire it is the
/// status `none`.
impl From<Option<CredentialStatus>> for CredentialStatusDto {
    fn from(value: Option<CredentialStatus>) -> Self {
        match value {
            None => Self::None,
            Some(CredentialStatus::Declared) => Self::Declared,
            Some(CredentialStatus::Active) => Self::Active,
            Some(CredentialStatus::Expired) => Self::Expired,
        }
    }
}

/// The effective-row inheritance status for the REST transport layer
/// (ADR-0004, "Read actions follow the projection").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[toolkit_macros::api_dto(response)]
pub enum InheritanceStatusDto {
    Own,
    Inherited,
    Overridden,
    Suppressed,
}

impl From<InheritanceStatus> for InheritanceStatusDto {
    fn from(value: InheritanceStatus) -> Self {
        match value {
            InheritanceStatus::Own => Self::Own,
            InheritanceStatus::Inherited => Self::Inherited,
            InheritanceStatus::Overridden => Self::Overridden,
            InheritanceStatus::Suppressed => Self::Suppressed,
        }
    }
}

/// Serde helper for RFC 7396 JSON-Merge-Patch tri-state fields: distinguishes
/// an omitted key (`None`), an explicit JSON `null` (`Some(None)`), and a
/// value (`Some(Some(v))`). Pair with
/// `#[serde(default, deserialize_with = "deserialize_double_option")]`.
#[allow(clippy::option_option)]
pub(crate) fn deserialize_double_option<'de, T, D>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(de).map(Some)
}

/// [`deserialize_double_option`] for `secret`: anything but a string or
/// `null` is rejected with a fixed message, so the rejected input (a numeric
/// PIN, say) never reaches an error body or a log line.
#[allow(clippy::option_option)]
pub(crate) fn deserialize_secret<'de, D>(de: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <Option<String> as serde::Deserialize>::deserialize(de)
        .map(Some)
        .map_err(|_| serde::de::Error::custom("secret must be a string or null"))
}

/// Request body for `PUT /credstore/v1/credentials/{ref}` (ADR-0007; tri-state
/// `secret`): a whole-credential replace. `secret` is
/// tri-state (`Option<Option<String>>`, like [`CredentialPatchDto::secret`])
/// so its *absence* — rejected with the typed `SECRET_REQUIRED` reason rather
/// than a generic deserialization error — can be told apart from an explicit
/// JSON `null` (no value is written: a value-less create, or a value
/// removal/no-op on replace) and from a string (the value is written).
///
/// `Debug` is hand-written to redact `secret`.
#[derive(Clone, PartialEq, Eq)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[allow(clippy::option_option)]
pub struct PutCredentialRequestDto {
    /// Full GTS type id. Required on create; on replace it must equal the
    /// stored type (`TYPE_IMMUTABLE` otherwise).
    #[serde(default, rename = "type")]
    pub secret_type: Option<String>,
    /// Sharing mode — required (ADR-0004).
    pub sharing: SharingModeDto,
    /// Suppression policy; defaults to `inherit`.
    #[serde(default)]
    pub fallback: FallbackDto,
    /// Expiry instant (RFC 3339); only for expirable types. A `PUT` is a
    /// whole-value replace: omitting `expires_at` clears a stored expiry.
    #[serde(default)]
    #[schema(format = DateTime)]
    pub expires_at: Option<String>,
    /// The secret to write. Required at the wire — absent is `400
    /// SECRET_REQUIRED` — but once present it is tri-state: a string writes a
    /// value, an explicit `null` writes none (ADR-0007, "PUT: whole replace, secret tri-state").
    #[serde(default, deserialize_with = "deserialize_secret")]
    #[schema(value_type = Option<String>)]
    pub secret: Option<Option<String>>,
}

impl std::fmt::Debug for PutCredentialRequestDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PutCredentialRequestDto")
            .field("secret_type", &self.secret_type)
            .field("sharing", &self.sharing)
            .field("fallback", &self.fallback)
            .field("expires_at", &self.expires_at)
            .field(
                "secret",
                &match &self.secret {
                    None => "<absent>",
                    Some(None) => "<null>",
                    Some(Some(_)) => "[REDACTED]",
                },
            )
            .finish()
    }
}

/// Request body for `PATCH /credstore/v1/credentials/{ref}` (ADR-0004): an
/// RFC 7396 JSON Merge Patch. Every field is tri-state (`Option<Option<T>>`):
/// absent (untouched), explicit `null`, or a value. `secret_type`/`sharing`/
/// `fallback` have no valid `null` state on the wire (rejected as
/// `NULL_NOT_ALLOWED` by the handler, since none is a nullable column);
/// `expires_at`/`secret` do — `null` clears/removes them.
///
/// `Debug` is hand-written to redact `secret`.
#[derive(Clone, PartialEq, Eq)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[allow(clippy::option_option)]
pub struct CredentialPatchDto {
    #[serde(
        default,
        rename = "type",
        deserialize_with = "deserialize_double_option"
    )]
    #[schema(value_type = Option<String>)]
    pub secret_type: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<SharingModeDto>)]
    pub sharing: Option<Option<SharingModeDto>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<FallbackDto>)]
    pub fallback: Option<Option<FallbackDto>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    #[schema(value_type = Option<String>)]
    pub expires_at: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_secret")]
    #[schema(value_type = Option<String>)]
    pub secret: Option<Option<String>>,
}

impl std::fmt::Debug for CredentialPatchDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialPatchDto")
            .field("secret_type", &self.secret_type)
            .field("sharing", &self.sharing)
            .field("fallback", &self.fallback)
            .field("expires_at", &self.expires_at)
            .field(
                "secret",
                &match &self.secret {
                    None => "<absent>",
                    Some(None) => "<null>",
                    Some(Some(_)) => "[REDACTED]",
                },
            )
            .finish()
    }
}

/// Response body for both `GET /credstore/v1/credentials/{ref}` and each item
/// of the metadata `GET /credstore/v1/credentials` (the secret collection read
/// serves [`SecretListItemDto`], the same wire fields) (ADR-0004, "Read actions follow the
/// projection": why one item shape, and why writes do not follow `$select`): one shape for both
/// addresses. `secret` is populated only on the point read, when `$select` names it (the
/// collection read carries the secret in [`SecretListItemDto`]), and only for an item the caller may
/// read; absent from the wire entirely otherwise — including when the item's
/// value could not be served (refused or missing — omitted by the
/// domain layer already — or the record has expired, in which case the item
/// stays with its metadata).
///
/// `Debug` is hand-written to redact `secret`.
#[derive(Clone, PartialEq, Eq)]
#[toolkit_macros::api_dto(response)]
pub struct CredentialDto {
    pub reference: String,
    #[serde(rename = "type")]
    pub secret_type: String,
    pub sharing: SharingModeDto,
    /// The caller's own row's suppression policy; absent when the caller
    /// holds no row under the reference (`status: none`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<FallbackDto>,
    pub status: CredentialStatusDto,
    pub inheritance: InheritanceStatusDto,
    /// The caller's own row's version; absent iff `status` is `none`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    /// The caller's own row's last-write instant; absent iff `status` is
    /// `none`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(format = DateTime)]
    pub updated_at: Option<String>,
    /// Subject id that created the caller's own row; absent iff `status` is
    /// `none`. Never populated from an ancestor's row — an inherited entry
    /// must not disclose identifiers from another tenant, and a caller who
    /// needs the ancestor's owner acts in that tenant's context and reads
    /// it there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(format = DateTime)]
    pub expires_at: Option<String>,
    /// The decrypted secret — present only when `$select` names it (point
    /// read or collection read), and only for an item the caller may
    /// read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

impl std::fmt::Debug for CredentialDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialDto")
            .field("reference", &self.reference)
            .field("type", &self.secret_type)
            .field("sharing", &self.sharing)
            .field("fallback", &self.fallback)
            .field("status", &self.status)
            .field("inheritance", &self.inheritance)
            .field("version", &self.version)
            .field("updated_at", &self.updated_at)
            .field("owner_id", &self.owner_id)
            .field("expires_at", &self.expires_at)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// One item of `GET /credstore/v1/credentials` when `$select` names `secret`
/// (ADR-0004: only `reference`, `type`, `expires_at` and `secret` are
/// selectable beside it): the same wire fields and formats as the matching
/// fields of [`CredentialDto`], and nothing administrative. `secret` is absent
/// when the item's record has expired.
///
/// `Debug` is hand-written to redact `secret`.
#[derive(Clone, PartialEq, Eq)]
#[toolkit_macros::api_dto(response)]
pub struct SecretListItemDto {
    pub reference: String,
    #[serde(rename = "type")]
    pub secret_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(format = DateTime)]
    pub expires_at: Option<String>,
    /// The decrypted secret; absent for an expired item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

impl std::fmt::Debug for SecretListItemDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretListItemDto")
            .field("reference", &self.reference)
            .field("type", &self.secret_type)
            .field("expires_at", &self.expires_at)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl SecretListItemDto {
    /// Convert one domain [`SecretListItem`] into the REST DTO shape.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::Internal`] if `expires_at` fails to format as
    /// RFC 3339, or the value is not valid UTF-8 (never expected in
    /// practice).
    pub fn try_from_item(item: &SecretListItem) -> Result<Self, DomainError> {
        let expires_at = item
            .expires_at
            .map(|at| {
                at.format(&time::format_description::well_known::Rfc3339)
                    .map_err(|e| DomainError::internal(format!("expires_at failed to format: {e}")))
            })
            .transpose()?;
        let secret = item
            .secret
            .as_ref()
            .map(|v| {
                String::from_utf8(v.as_bytes().to_vec()).map_err(|_| {
                    DomainError::internal(
                        "secret value is not valid UTF-8 and cannot be encoded for the REST \
                         transport",
                    )
                })
            })
            .transpose()?;
        Ok(Self {
            reference: item.reference.as_ref().to_owned(),
            secret_type: item.secret_type.clone(),
            expires_at,
            secret,
        })
    }
}

impl CredentialDto {
    /// Convert the domain [`Credential`] into the REST DTO shape, with no
    /// secret (the unselected point read, or a collection
    /// item).
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::Internal`] if `updated_at`/`expires_at` fail to
    /// format as RFC 3339 (never expected in practice).
    pub fn try_from_credential(c: &Credential) -> Result<Self, DomainError> {
        Self::build(c, None)
    }

    /// Convert a resolved [`Credential`] plus an optional decrypted value
    /// (the point read's projection-aware shape, ADR-0004, "Read actions follow the projection") into
    /// the REST DTO.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::Internal`] if `updated_at`/`expires_at` fail to
    /// format as RFC 3339, or `secret` is not valid UTF-8.
    pub fn try_from_parts(
        c: &Credential,
        value: Option<&SecretValue>,
    ) -> Result<Self, DomainError> {
        Self::build(c, value)
    }

    fn build(c: &Credential, value: Option<&SecretValue>) -> Result<Self, DomainError> {
        let own = c.own.as_ref();
        let updated_at = own
            .map(|o| o.updated_at)
            .map(|at| {
                at.format(&time::format_description::well_known::Rfc3339)
                    .map_err(|e| DomainError::internal(format!("updated_at failed to format: {e}")))
            })
            .transpose()?;
        let expires_at = c
            .expires_at
            .map(|at| {
                at.format(&time::format_description::well_known::Rfc3339)
                    .map_err(|e| DomainError::internal(format!("expires_at failed to format: {e}")))
            })
            .transpose()?;
        let secret = value
            .map(|v| {
                String::from_utf8(v.as_bytes().to_vec()).map_err(|_| {
                    DomainError::internal(
                        "secret value is not valid UTF-8 and cannot be encoded for the REST \
                         transport",
                    )
                })
            })
            .transpose()?;
        Ok(Self {
            reference: c.reference.as_ref().to_owned(),
            secret_type: c.secret_type.clone(),
            sharing: c.sharing.into(),
            fallback: own.map(|o| o.fallback.into()),
            status: own.map(|o| o.status).into(),
            inheritance: c.inheritance.into(),
            version: own.map(|o| o.validator.version),
            updated_at,
            owner_id: own.map(|o| o.owner_id.0.to_string()),
            expires_at,
            secret,
        })
    }
}

#[cfg(test)]
#[path = "dto_tests.rs"]
mod tests;
