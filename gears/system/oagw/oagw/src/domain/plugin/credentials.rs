//! The auth config keys that hold credential-store references. Writes check
//! these references (format and access); the auth plugins read the same keys.

use std::collections::HashMap;

use credstore_sdk::{CredStoreError, SecretRef};
use toolkit_macros::domain_model;

use crate::domain::gateway_headers::is_gateway_owned_header;
use crate::domain::plugin::PluginError;

#[cfg(test)]
use crate::domain::gts_helpers::{
    APIKEY_AUTH_PLUGIN_ID, AWS_SIGV4_AUTH_PLUGIN_ID, BASIC_AUTH_PLUGIN_ID, NOOP_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID, OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_PRIVATE_KEY_JWT_AUTH_PLUGIN_ID,
};

/// Auth config key of the `apikey` plugin's secret reference.
pub const SECRET_REF_KEY: &str = "secret_ref";
/// Auth config key of the OAuth2 plugins' client id reference.
pub const CLIENT_ID_REF_KEY: &str = "client_id_ref";
/// Auth config key of the OAuth2 plugins' client secret reference.
pub const CLIENT_SECRET_REF_KEY: &str = "client_secret_ref";
/// Auth config key of the AWS SigV4 plugin's access key id reference.
pub const ACCESS_KEY_ID_REF_KEY: &str = "access_key_id_ref";
/// Auth config key of the AWS SigV4 plugin's secret access key reference.
pub const SECRET_ACCESS_KEY_REF_KEY: &str = "secret_access_key_ref";
/// Auth config key of the AWS SigV4 plugin's session token reference.
pub const SESSION_TOKEN_REF_KEY: &str = "session_token_ref";
/// Auth config key of the `private_key_jwt` plugin's signing key reference.
pub const PRIVATE_KEY_REF_KEY: &str = "private_key_ref";
/// Auth config key of the HTTP Basic plugin's user name reference.
pub const USERNAME_REF_KEY: &str = "username_ref";
/// Auth config key of the HTTP Basic plugin's password reference.
pub const PASSWORD_REF_KEY: &str = "password_ref";

/// An auth config key that holds a credential reference.
#[domain_model]
#[derive(Debug, Clone, Copy)]
pub struct CredentialKey {
    /// The key in `auth.config`.
    pub key: &'static str,
    /// The field a violation about it names (`auth.config.<key>`).
    pub field: &'static str,
}

const SECRET_REF: CredentialKey = CredentialKey {
    key: SECRET_REF_KEY,
    field: oagw_sdk::precondition::SECRET_REF,
};
const CLIENT_ID_REF: CredentialKey = CredentialKey {
    key: CLIENT_ID_REF_KEY,
    field: oagw_sdk::precondition::CLIENT_ID_REF,
};
const CLIENT_SECRET_REF: CredentialKey = CredentialKey {
    key: CLIENT_SECRET_REF_KEY,
    field: oagw_sdk::precondition::CLIENT_SECRET_REF,
};
const ACCESS_KEY_ID_REF: CredentialKey = CredentialKey {
    key: ACCESS_KEY_ID_REF_KEY,
    field: oagw_sdk::precondition::ACCESS_KEY_ID_REF,
};
const SECRET_ACCESS_KEY_REF: CredentialKey = CredentialKey {
    key: SECRET_ACCESS_KEY_REF_KEY,
    field: oagw_sdk::precondition::SECRET_ACCESS_KEY_REF,
};
const SESSION_TOKEN_REF: CredentialKey = CredentialKey {
    key: SESSION_TOKEN_REF_KEY,
    field: oagw_sdk::precondition::SESSION_TOKEN_REF,
};
const PRIVATE_KEY_REF: CredentialKey = CredentialKey {
    key: PRIVATE_KEY_REF_KEY,
    field: oagw_sdk::precondition::PRIVATE_KEY_REF,
};
const USERNAME_REF: CredentialKey = CredentialKey {
    key: USERNAME_REF_KEY,
    field: oagw_sdk::precondition::USERNAME_REF,
};
const PASSWORD_REF: CredentialKey = CredentialKey {
    key: PASSWORD_REF_KEY,
    field: oagw_sdk::precondition::PASSWORD_REF,
};

/// Every key an implemented auth plugin reads a credential reference from,
/// in the order writes check them. A write checks each one present in
/// `auth.config`, whatever the configured plugin: a `secret_ref` was checked
/// on every plugin before the OAuth2 keys were added, and a stored value
/// stays valid if the upstream later switches to a plugin that reads it.
pub const CREDENTIAL_KEYS: &[CredentialKey] = &[
    SECRET_REF,
    CLIENT_ID_REF,
    CLIENT_SECRET_REF,
    ACCESS_KEY_ID_REF,
    SECRET_ACCESS_KEY_REF,
    SESSION_TOKEN_REF,
    PRIVATE_KEY_REF,
    USERNAME_REF,
    PASSWORD_REF,
];

/// The credential references an implemented auth plugin reads: the ones it
/// needs and the ones it reads when present.
#[cfg(test)]
#[domain_model]
pub struct PluginCredentialKeys {
    /// Without any one of these the plugin refuses its config.
    pub required: &'static [CredentialKey],
    /// Read when present.
    pub optional: &'static [CredentialKey],
}

/// The credential references each implemented auth plugin reads. The
/// OAuth2 plugins read these constants (the `private_key_jwt` one through
/// [`PrivateKeyJwtConfig::parse`]); the `apikey` plugin reads `secret_ref`
/// through [`ApiKeyAuthConfig::parse`], the AWS SigV4 plugin its keys
/// through `AwsSigV4AuthConfig::parse`, the HTTP Basic plugin its keys
/// through `BasicAuthConfig::parse`. Tests in `infra::plugin::registry`
/// keep the list complete, check each plugin needs exactly the required keys
/// and reads the optional ones, and that every one is in [`CREDENTIAL_KEYS`].
#[cfg(test)]
pub const AUTH_PLUGIN_CREDENTIAL_KEYS: &[(&str, PluginCredentialKeys)] = &[
    (
        NOOP_AUTH_PLUGIN_ID,
        PluginCredentialKeys {
            required: &[],
            optional: &[],
        },
    ),
    (
        APIKEY_AUTH_PLUGIN_ID,
        PluginCredentialKeys {
            required: &[SECRET_REF],
            optional: &[],
        },
    ),
    (
        OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
        PluginCredentialKeys {
            required: &[CLIENT_ID_REF, CLIENT_SECRET_REF],
            optional: &[],
        },
    ),
    (
        OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID,
        PluginCredentialKeys {
            required: &[CLIENT_ID_REF, CLIENT_SECRET_REF],
            optional: &[],
        },
    ),
    (
        AWS_SIGV4_AUTH_PLUGIN_ID,
        PluginCredentialKeys {
            required: &[ACCESS_KEY_ID_REF, SECRET_ACCESS_KEY_REF],
            optional: &[SESSION_TOKEN_REF],
        },
    ),
    (
        OAUTH2_CLIENT_CRED_PRIVATE_KEY_JWT_AUTH_PLUGIN_ID,
        PluginCredentialKeys {
            required: &[CLIENT_ID_REF, PRIVATE_KEY_REF],
            optional: &[],
        },
    ),
    (
        BASIC_AUTH_PLUGIN_ID,
        PluginCredentialKeys {
            required: &[USERNAME_REF, PASSWORD_REF],
            optional: &[],
        },
    ),
];

/// What kind of failure `e` is. The credential store's own text is not used:
/// it may quote the reference, which never goes to logs or errors (F0008).
pub(crate) fn credstore_error_kind(e: &credstore_sdk::CredStoreError) -> &'static str {
    use credstore_sdk::CredStoreError as E;
    match e {
        E::Invalid { .. } => "invalid secret reference",
        E::PermissionDenied => "access denied",
        E::NotFound => "secret not found",
        E::AlreadyExists => "secret already exists",
        E::PreconditionFailed => "write precondition failed",
        E::SecretExpired => "secret expired",
        E::OwnerAboveBound => "secret owner above the bound",
        E::Unavailable { .. } => "service unavailable",
        E::UnsupportedTransition { .. } => "unsupported sharing transition",
        E::TypeConflict { .. } => "secret type violation",
        E::Internal { .. } => "internal error",
        _ => "credential store error",
    }
}

/// The auth plugin error for a failed credential store read of the secret
/// referenced by `auth.config.<key>`, the same classification `request_ref`
/// mode uses: a missing or refused secret is not found, an outage is
/// unavailable (with the store's retry hint), an expired secret is not found
/// (the read fails closed, never falls back to another credential), an error
/// only a write can cause is internal. The error names the key and the kind, never the
/// reference or the store's text (F0008).
pub(crate) fn credstore_read_error(key: &'static str, e: &CredStoreError) -> PluginError {
    match e {
        CredStoreError::NotFound
        | CredStoreError::PermissionDenied
        | CredStoreError::SecretExpired
        | CredStoreError::Invalid { .. } => PluginError::SecretNotFound {
            key,
            kind: credstore_error_kind(e),
        },
        CredStoreError::Unavailable { retry_after, .. } => {
            PluginError::CredentialStoreUnavailable {
                detail: format!(
                    "credential store unavailable for auth.config.{key}: {}",
                    credstore_error_kind(e)
                ),
                retry_after: *retry_after,
            }
        }
        CredStoreError::Internal { .. } => PluginError::CredentialStoreUnavailable {
            detail: format!(
                "credential store unavailable for auth.config.{key}: {}",
                credstore_error_kind(e)
            ),
            retry_after: None,
        },
        _ => PluginError::Internal(format!(
            "credential store error for auth.config.{key}: {}",
            credstore_error_kind(e)
        )),
    }
}

/// The auth plugin error for a read that found no secret under the
/// reference in `auth.config.<key>`.
pub(crate) fn secret_missing(key: &'static str) -> PluginError {
    PluginError::SecretNotFound {
        key,
        kind: credstore_error_kind(&CredStoreError::NotFound),
    }
}

/// An auth config entry that references a secret in the credential store.
#[domain_model]
#[derive(Debug, Clone, Copy)]
pub struct CredentialRef<'a> {
    /// The field a violation names: `auth.config.<key>`.
    pub field: &'static str,
    /// The reference as configured.
    pub value: &'a str,
}

// ---------------------------------------------------------------------------
// Credential mode of the API-key plugin (ADR-0022)
// ---------------------------------------------------------------------------

/// Auth config key of the API-key plugin's credential mode.
pub const CREDENTIAL_MODE_KEY: &str = "credential_mode";
/// Auth config key of the secret types a `request_ref` upstream accepts.
pub const REQUEST_SECRET_TYPES_KEY: &str = "request_secret_types";

/// Auth config key of the header the API-key plugin sets.
pub const HEADER_KEY: &str = "header";
/// Auth config key of the prefix the API-key plugin puts before the secret.
pub const PREFIX_KEY: &str = "prefix";

/// The field a missing API-key `secret_ref` names.
pub const SECRET_REF_FIELD: &str = oagw_sdk::precondition::SECRET_REF;
/// The field an auth header name violation names.
pub const HEADER_FIELD: &str = "auth.config.header";
/// The field an API-key `prefix` violation names.
pub const PREFIX_FIELD: &str = "auth.config.prefix";
/// The longest API-key `prefix` a write accepts, in bytes. Real prefixes are
/// a scheme and a space (`Bearer `, `Token `).
pub const MAX_PREFIX_LEN: usize = 64;
/// The field a `credential_mode` violation names.
pub const CREDENTIAL_MODE_FIELD: &str = "auth.config.credential_mode";
/// The field a `request_secret_types` violation names.
pub const REQUEST_SECRET_TYPES_FIELD: &str = "auth.config.request_secret_types";

/// Where the API-key plugin takes the key it injects from.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialMode {
    /// The configured `secret_ref` (the default, and the behavior before
    /// ADR-0022).
    Config,
    /// The request's `X-OAGW-Secret-Ref`, else the configured default.
    RequestRef,
}

impl CredentialMode {
    /// Stored value of [`Self::Config`].
    pub const CONFIG: &'static str = "config";
    /// Stored value of [`Self::RequestRef`].
    pub const REQUEST_REF: &'static str = "request_ref";

    /// The stored value, also the `credential_mode` metric label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => Self::CONFIG,
            Self::RequestRef => Self::REQUEST_REF,
        }
    }

    /// The mode of an effective auth config: [`Self::RequestRef`] only for
    /// the API-key plugin with `credential_mode = request_ref`. Any other
    /// plugin, no auth, or another value reads as [`Self::Config`]; writes
    /// reject unknown values, so a stored row cannot hold one.
    #[must_use]
    pub fn of(auth: Option<&crate::domain::model::AuthConfig>) -> Self {
        let Some(auth) = auth else {
            return Self::Config;
        };
        if auth.plugin_type != crate::domain::gts_helpers::APIKEY_AUTH_PLUGIN_ID {
            return Self::Config;
        }
        match auth
            .config
            .as_ref()
            .and_then(|c| c.get(CREDENTIAL_MODE_KEY))
            .map(String::as_str)
        {
            Some(Self::REQUEST_REF) => Self::RequestRef,
            _ => Self::Config,
        }
    }

    /// Parse a stored value; an absent key is [`Self::Config`]. `None` for
    /// an unknown value.
    #[must_use]
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            None | Some(Self::CONFIG) => Some(Self::Config),
            Some(Self::REQUEST_REF) => Some(Self::RequestRef),
            Some(_) => None,
        }
    }
}

/// Split a stored `request_secret_types` value into its entries: GTS type
/// ids separated by commas, surrounding whitespace ignored. `None` when an
/// entry is empty.
#[must_use]
pub fn split_request_secret_types(value: &str) -> Option<Vec<&str>> {
    value
        .split(',')
        .map(str::trim)
        .map(|entry| (!entry.is_empty()).then_some(entry))
        .collect()
}

// ---------------------------------------------------------------------------
// Parsing: one place for the credential reference and the API-key config
// ---------------------------------------------------------------------------

/// The scheme a credential reference may carry.
pub const CRED_SCHEME: &str = "cred://";

/// Parse a credential reference, with or without the `cred://` scheme,
/// without asking the credential store whether it exists. The write checks,
/// the API-key config and the `X-OAGW-Secret-Ref` header all use it.
///
/// # Errors
///
/// The credential store's syntax error for a malformed reference
/// ([`CredStoreError::Invalid`]).
pub fn parse_credential_ref(value: &str) -> Result<SecretRef, CredStoreError> {
    SecretRef::new(value.strip_prefix(CRED_SCHEME).unwrap_or(value)).map_err(CredStoreError::from)
}

/// Parse the credential reference configured in `field` (`auth.config.<key>`).
///
/// # Errors
///
/// A violation of `field` for a malformed reference, without quoting it.
pub(crate) fn credential_ref(
    value: &str,
    field: &'static str,
) -> Result<SecretRef, AuthConfigError> {
    parse_credential_ref(value).map_err(|e| {
        let reason = match &e {
            CredStoreError::Invalid { detail, .. } => detail.clone(),
            // The store's own text may quote the reference (F0008).
            other => credstore_error_kind(other).to_owned(),
        };
        AuthConfigError::new(
            field,
            oagw_sdk::field::VALIDATION,
            format!("{field}: invalid credential reference: {reason}"),
        )
    })
}

/// Why an auth config cannot be used: the field it names, the violation
/// reason code and a message. Never quotes a credential reference. A write
/// turns it into a 400 field violation; the proxy, reading a row stored
/// before a check existed, into 401 `AUTH_PLUGIN_INTERNAL`.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthConfigError {
    /// The field the violation names (`auth.config.<key>`).
    pub field: &'static str,
    /// The violation reason code (`oagw_sdk::field::*`).
    pub reason: &'static str,
    /// A human-readable explanation.
    pub detail: String,
}

impl AuthConfigError {
    /// A violation of `field` with `reason`, explained by `detail`.
    pub(crate) fn new(
        field: &'static str,
        reason: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            field,
            reason,
            detail: detail.into(),
        }
    }
}

/// The credential mode of an auth config: absent is `config`.
///
/// # Errors
///
/// An unknown value, on `auth.config.credential_mode`.
pub fn parse_credential_mode(
    config: Option<&HashMap<String, String>>,
) -> Result<CredentialMode, AuthConfigError> {
    CredentialMode::parse(
        config
            .and_then(|c| c.get(CREDENTIAL_MODE_KEY))
            .map(String::as_str),
    )
    .ok_or_else(|| {
        AuthConfigError::new(
            CREDENTIAL_MODE_FIELD,
            oagw_sdk::field::INVALID_VALUE,
            format!(
                "{CREDENTIAL_MODE_FIELD}: must be '{}' or '{}'",
                CredentialMode::CONFIG,
                CredentialMode::REQUEST_REF
            ),
        )
    })
}

/// The `request_secret_types` allowlist (ADR-0022 guard 4): `None` when
/// absent, else the GTS type ids it lists.
///
/// # Errors
///
/// On `auth.config.request_secret_types`: set outside `request_ref` mode,
/// or not a comma-separated list of well-formed GTS type ids.
pub fn parse_request_secret_types(
    config: Option<&HashMap<String, String>>,
    mode: CredentialMode,
) -> Result<Option<Vec<String>>, AuthConfigError> {
    let Some(types) = config.and_then(|c| c.get(REQUEST_SECRET_TYPES_KEY)) else {
        return Ok(None);
    };
    if mode != CredentialMode::RequestRef {
        return Err(AuthConfigError::new(
            REQUEST_SECRET_TYPES_FIELD,
            oagw_sdk::field::VALIDATION,
            format!(
                "{REQUEST_SECRET_TYPES_FIELD}: allowed only with {CREDENTIAL_MODE_KEY} '{}'",
                CredentialMode::REQUEST_REF
            ),
        ));
    }
    let malformed = || {
        AuthConfigError::new(
            REQUEST_SECRET_TYPES_FIELD,
            oagw_sdk::field::INVALID_GTS_FORMAT,
            format!("{REQUEST_SECRET_TYPES_FIELD}: must be a comma-separated list of GTS type ids"),
        )
    };
    let entries = split_request_secret_types(types).ok_or_else(malformed)?;
    for entry in &entries {
        gts::GtsTypeId::try_new(entry).map_err(|_| malformed())?;
    }
    Ok(Some(entries.into_iter().map(str::to_owned).collect()))
}

/// The API-key auth plugin's config, parsed once. The write check, the
/// plugin (`config` mode) and the proxy's `request_ref` path all read it
/// through [`Self::parse`], so the three cannot drift apart.
#[domain_model]
#[derive(Clone)]
pub struct ApiKeyAuthConfig {
    /// Where the key comes from.
    pub mode: CredentialMode,
    /// The header the key goes in: a valid header name, lowercase.
    pub header: String,
    /// What goes before the key value; empty when unset.
    pub prefix: String,
    /// The configured secret: required in `config` mode, the optional
    /// default in `request_ref` mode.
    pub secret_ref: Option<SecretRef>,
    /// The secret types a `request_ref` upstream accepts; `None` accepts any.
    pub request_secret_types: Option<Vec<String>>,
}

impl ApiKeyAuthConfig {
    /// Parse what the plugin needs to run: a known mode, a `header` that is
    /// a valid header name, a well-formed `secret_ref` (required in `config`
    /// mode), and a well-formed `request_secret_types` only in `request_ref`
    /// mode. Used on every request as well as on writes, so it holds only
    /// rules every stored row was written under; newer rules are in
    /// [`Self::check_write_policy`].
    ///
    /// # Errors
    ///
    /// The first violation, naming its field.
    pub fn parse(config: Option<&HashMap<String, String>>) -> Result<Self, AuthConfigError> {
        let get = |key: &str| config.and_then(|c| c.get(key));
        let mode = parse_credential_mode(config)?;
        let header = get(HEADER_KEY)
            .ok_or_else(|| {
                AuthConfigError::new(
                    HEADER_FIELD,
                    oagw_sdk::field::REQUIRED,
                    format!("{HEADER_FIELD}: required by the API-key auth plugin"),
                )
            })?
            .to_ascii_lowercase();
        if http::HeaderName::from_bytes(header.as_bytes()).is_err() {
            return Err(AuthConfigError::new(
                HEADER_FIELD,
                oagw_sdk::field::INVALID_VALUE,
                format!("{HEADER_FIELD}: not a valid header name"),
            ));
        }
        let prefix = get(PREFIX_KEY).cloned().unwrap_or_default();
        let secret_ref = get(SECRET_REF_KEY)
            .map(|value| {
                parse_credential_ref(value).map_err(|e| {
                    let reason = match &e {
                        CredStoreError::Invalid { detail, .. } => detail.clone(),
                        // The store's own text may quote the reference (F0008).
                        other => credstore_error_kind(other).to_owned(),
                    };
                    AuthConfigError::new(
                        SECRET_REF_FIELD,
                        oagw_sdk::field::VALIDATION,
                        format!("{SECRET_REF_FIELD}: invalid credential reference: {reason}"),
                    )
                })
            })
            .transpose()?;
        if mode == CredentialMode::Config && secret_ref.is_none() {
            return Err(AuthConfigError::new(
                SECRET_REF_FIELD,
                oagw_sdk::field::REQUIRED,
                format!(
                    "{SECRET_REF_FIELD}: required with {CREDENTIAL_MODE_KEY} '{}'",
                    CredentialMode::CONFIG
                ),
            ));
        }
        let request_secret_types = parse_request_secret_types(config, mode)?;
        Ok(Self {
            mode,
            header,
            prefix,
            secret_ref,
            request_secret_types,
        })
    }

    /// Rules added after rows may already have been stored, so only writes
    /// apply them: the `header` is not one the gateway sets or strips itself
    /// ([`is_gateway_owned_header`]), and a `prefix` is a valid header value
    /// of at most [`MAX_PREFIX_LEN`] bytes.
    ///
    /// # Errors
    ///
    /// The first violation, naming its field.
    pub fn check_write_policy(&self) -> Result<(), AuthConfigError> {
        if is_gateway_owned_header(&self.header) {
            return Err(AuthConfigError::new(
                HEADER_FIELD,
                oagw_sdk::field::INVALID_VALUE,
                format!(
                    "{HEADER_FIELD}: '{}' is set or stripped by the gateway and cannot carry the key",
                    self.header
                ),
            ));
        }
        if self.prefix.len() > MAX_PREFIX_LEN || http::HeaderValue::from_str(&self.prefix).is_err()
        {
            return Err(AuthConfigError::new(
                PREFIX_FIELD,
                oagw_sdk::field::INVALID_VALUE,
                format!(
                    "{PREFIX_FIELD}: must be a valid header value of at most {MAX_PREFIX_LEN} bytes"
                ),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// OAuth2 `private_key_jwt` client authentication (RFC 7523 §2.2)
// ---------------------------------------------------------------------------

/// Auth config key of the `private_key_jwt` plugin's signing algorithm.
pub const SIGNING_ALG_KEY: &str = "signing_alg";
/// Auth config key of the `private_key_jwt` plugin's optional `kid` header.
pub const KID_KEY: &str = "kid";
/// Auth config key of the `private_key_jwt` plugin's optional assertion
/// `aud`.
pub const AUDIENCE_KEY: &str = "audience";
/// Auth config key of the OAuth2 plugins' direct token endpoint.
pub const TOKEN_ENDPOINT_KEY: &str = "token_endpoint";
/// Auth config key of the OAuth2 plugins' OIDC issuer (Discovery).
pub const ISSUER_URL_KEY: &str = "issuer_url";

/// The field a `private_key_ref` violation names.
pub const PRIVATE_KEY_REF_FIELD: &str = oagw_sdk::precondition::PRIVATE_KEY_REF;
/// The field a `client_id_ref` violation names.
pub const CLIENT_ID_REF_FIELD: &str = oagw_sdk::precondition::CLIENT_ID_REF;
/// The field a `client_secret_ref` violation names.
pub const CLIENT_SECRET_REF_FIELD: &str = oagw_sdk::precondition::CLIENT_SECRET_REF;
/// The field a `signing_alg` violation names.
pub const SIGNING_ALG_FIELD: &str = "auth.config.signing_alg";
/// The field a `kid` violation names.
pub const KID_FIELD: &str = "auth.config.kid";
/// The field an `audience` violation names.
pub const AUDIENCE_FIELD: &str = "auth.config.audience";
/// The field a `token_endpoint` violation names.
pub const TOKEN_ENDPOINT_FIELD: &str = "auth.config.token_endpoint";
/// The field an `issuer_url` violation names.
pub const ISSUER_URL_FIELD: &str = "auth.config.issuer_url";
/// The longest `kid` a config accepts, in characters (JSON Schema
/// `maxLength`).
pub const MAX_KID_LEN: usize = 256;
/// The longest `audience` a config accepts, in characters.
pub const MAX_AUDIENCE_LEN: usize = 2048;

/// JWS algorithm the client assertion is signed with: the ones the
/// token client supports.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningAlg {
    /// ECDSA P-256 with SHA-256; the key is a P-256 key.
    Es256,
    /// RSASSA-PKCS1-v1_5 with SHA-256; the key is an RSA key.
    Rs256,
    /// RSASSA-PSS with SHA-256; the key is an RSA key.
    Ps256,
}

impl SigningAlg {
    /// Every algorithm, in the order the config schema lists them.
    pub const ALL: [Self; 3] = [Self::Es256, Self::Rs256, Self::Ps256];

    /// The stored value (the JWS `alg` name).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Es256 => "ES256",
            Self::Rs256 => "RS256",
            Self::Ps256 => "PS256",
        }
    }

    /// Parse a stored value; exact match, `None` for anything else.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|alg| alg.as_str() == value)
    }
}

/// The `private_key_jwt` keys of an OAuth2 client-credentials config,
/// parsed once: the write check and the plugin both read them through
/// [`Self::parse`]. The token endpoint, `client_id_ref` and `scopes` are
/// read as for the client-secret plugins.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateKeyJwtConfig {
    /// Reference to the signing key: an unencrypted PKCS#8 PEM in the
    /// credential store.
    pub private_key_ref: String,
    /// Algorithm of the assertion; the key must be of its type.
    pub signing_alg: SigningAlg,
    /// `kid` header of the assertion, when the identity provider needs it to
    /// pick the registered public key.
    pub kid: Option<String>,
    /// `aud` of the assertion, when the identity provider expects something
    /// other than the token endpoint (its issuer, say). `None` sends the
    /// token endpoint the request goes to.
    pub audience: Option<String>,
}

/// An optional free-text key: when set, 1 to `max` characters (as JSON
/// Schema `maxLength` counts them) and no control characters.
fn optional_text(
    config: Option<&HashMap<String, String>>,
    key: &str,
    field: &'static str,
    max: usize,
) -> Result<Option<String>, AuthConfigError> {
    let value = config.and_then(|c| c.get(key)).cloned();
    if let Some(value) = &value
        && (value.is_empty() || value.chars().count() > max || value.chars().any(char::is_control))
    {
        return Err(AuthConfigError::new(
            field,
            oagw_sdk::field::INVALID_VALUE,
            format!("{field}: must be 1 to {max} characters without control characters"),
        ));
    }
    Ok(value)
}

/// One of `token_endpoint` and `issuer_url`, as an absolute URL.
fn check_token_endpoint(config: Option<&HashMap<String, String>>) -> Result<(), AuthConfigError> {
    let get = |key: &str| config.and_then(|c| c.get(key));
    let (key, field) = match (get(TOKEN_ENDPOINT_KEY), get(ISSUER_URL_KEY)) {
        (None, None) => {
            return Err(AuthConfigError::new(
                TOKEN_ENDPOINT_FIELD,
                oagw_sdk::field::REQUIRED,
                format!(
                    "{TOKEN_ENDPOINT_FIELD}: one of {TOKEN_ENDPOINT_KEY} or {ISSUER_URL_KEY} is required"
                ),
            ));
        }
        (Some(_), Some(_)) => {
            return Err(AuthConfigError::new(
                ISSUER_URL_FIELD,
                oagw_sdk::field::VALIDATION,
                format!(
                    "{ISSUER_URL_FIELD}: not allowed with {TOKEN_ENDPOINT_FIELD}; set exactly one"
                ),
            ));
        }
        (Some(_), None) => (TOKEN_ENDPOINT_KEY, TOKEN_ENDPOINT_FIELD),
        (None, Some(_)) => (ISSUER_URL_KEY, ISSUER_URL_FIELD),
    };
    if get(key).is_some_and(|value| url::Url::parse(value).is_err()) {
        return Err(AuthConfigError::new(
            field,
            oagw_sdk::field::INVALID_VALUE,
            format!("{field}: not an absolute URL"),
        ));
    }
    Ok(())
}

/// The write-time check of an OAuth2 plugin's `token_endpoint` and
/// `issuer_url`, whichever is set: the rules an upstream endpoint obeys. The
/// URL is `https://` (`http://` only when the gear allows plaintext
/// upstreams), has a host and no userinfo, and neither its hostname nor, for
/// an IP literal, its address is refused by the SSRF policy. Names are not
/// resolved here: the token client checks every address it connects to,
/// including the discovered `token_endpoint`. That exactly one of the two is
/// set is the plugin's check ([`check_token_endpoint`] for
/// `private_key_jwt`).
///
/// # Errors
///
/// The first violation, naming `auth.config.token_endpoint` or
/// `auth.config.issuer_url`.
pub fn check_oauth_endpoint(
    config: Option<&HashMap<String, String>>,
    ssrf: &crate::domain::ssrf::SsrfGuard,
    allow_http: bool,
) -> Result<(), AuthConfigError> {
    for (key, field) in [
        (TOKEN_ENDPOINT_KEY, TOKEN_ENDPOINT_FIELD),
        (ISSUER_URL_KEY, ISSUER_URL_FIELD),
    ] {
        if let Some(value) = config.and_then(|c| c.get(key)) {
            check_oauth_endpoint_url(value, field, ssrf, allow_http)?;
        }
    }
    Ok(())
}

fn check_oauth_endpoint_url(
    value: &str,
    field: &'static str,
    ssrf: &crate::domain::ssrf::SsrfGuard,
    allow_http: bool,
) -> Result<(), AuthConfigError> {
    let invalid =
        |detail: String| AuthConfigError::new(field, oagw_sdk::field::INVALID_VALUE, detail);
    let Ok(url) = url::Url::parse(value) else {
        return Err(invalid(format!("{field}: not an absolute URL")));
    };
    match url.scheme() {
        "https" => {}
        "http" if allow_http => {}
        "http" => {
            return Err(invalid(format!(
                "{field}: must be an https:// URL; plaintext http:// is not allowed"
            )));
        }
        _ => return Err(invalid(format!("{field}: must be an https:// URL"))),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(format!("{field}: must not carry credentials")));
    }
    let blocked = |what: String, why: &str| {
        AuthConfigError::new(
            field,
            oagw_sdk::field::VALIDATION,
            format!("{field}: {what} is blocked by SSRF protection: {why}"),
        )
    };
    match url.host() {
        None => Err(invalid(format!("{field}: the URL has no host"))),
        Some(url::Host::Domain(host)) => match ssrf.is_hostname_blocked(host) {
            Some(pattern) => Err(blocked(
                format!("hostname '{host}'"),
                &format!("matches '{pattern}'"),
            )),
            None => Ok(()),
        },
        Some(url::Host::Ipv4(ip)) => {
            check_ip(ssrf, ip.into()).map_err(|why| blocked(format!("IP address '{ip}'"), why))
        }
        Some(url::Host::Ipv6(ip)) => {
            check_ip(ssrf, ip.into()).map_err(|why| blocked(format!("IP address '{ip}'"), why))
        }
    }
}

/// The SSRF policy's reason for refusing `ip`, if it does.
fn check_ip(ssrf: &crate::domain::ssrf::SsrfGuard, ip: std::net::IpAddr) -> Result<(), &str> {
    if ssrf.is_ip_blocked(ip) {
        Err(ssrf.ip_block_reason(ip))
    } else {
        Ok(())
    }
}

impl PrivateKeyJwtConfig {
    /// Parse and check the keys: exactly one of `token_endpoint` and
    /// `issuer_url`, an absolute URL; `client_id_ref` and `private_key_ref`
    /// present, no `client_secret_ref` (the client authenticates with the
    /// key only), a known `signing_alg`, and a `kid` and an `audience`, when
    /// set, that are non-empty, at most [`MAX_KID_LEN`] and
    /// [`MAX_AUDIENCE_LEN`] characters and free of control characters.
    /// Reference syntax and access are checked like every other credential
    /// reference ([`CREDENTIAL_KEYS`]).
    ///
    /// # Errors
    ///
    /// The first violation, naming its field. Never quotes a reference.
    pub fn parse(config: Option<&HashMap<String, String>>) -> Result<Self, AuthConfigError> {
        let get = |key: &str| config.and_then(|c| c.get(key));
        check_token_endpoint(config)?;
        if get(CLIENT_SECRET_REF_KEY).is_some() {
            return Err(AuthConfigError::new(
                CLIENT_SECRET_REF_FIELD,
                oagw_sdk::field::VALIDATION,
                format!(
                    "{CLIENT_SECRET_REF_FIELD}: not allowed with private_key_jwt client \
                     authentication; the client authenticates with {PRIVATE_KEY_REF_FIELD}"
                ),
            ));
        }
        if get(CLIENT_ID_REF_KEY).is_none() {
            return Err(AuthConfigError::new(
                CLIENT_ID_REF_FIELD,
                oagw_sdk::field::REQUIRED,
                format!("{CLIENT_ID_REF_FIELD}: required by the OAuth2 auth plugins"),
            ));
        }
        let private_key_ref = get(PRIVATE_KEY_REF_KEY).cloned().ok_or_else(|| {
            AuthConfigError::new(
                PRIVATE_KEY_REF_FIELD,
                oagw_sdk::field::REQUIRED,
                format!(
                    "{PRIVATE_KEY_REF_FIELD}: required with private_key_jwt client authentication"
                ),
            )
        })?;
        let allowed = || {
            SigningAlg::ALL
                .iter()
                .map(|alg| format!("'{}'", alg.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let signing_alg = match get(SIGNING_ALG_KEY) {
            None => {
                return Err(AuthConfigError::new(
                    SIGNING_ALG_FIELD,
                    oagw_sdk::field::REQUIRED,
                    format!("{SIGNING_ALG_FIELD}: required; one of {}", allowed()),
                ));
            }
            Some(value) => SigningAlg::parse(value).ok_or_else(|| {
                AuthConfigError::new(
                    SIGNING_ALG_FIELD,
                    oagw_sdk::field::INVALID_VALUE,
                    format!("{SIGNING_ALG_FIELD}: must be one of {}", allowed()),
                )
            })?,
        };
        let kid = optional_text(config, KID_KEY, KID_FIELD, MAX_KID_LEN)?;
        let audience = optional_text(config, AUDIENCE_KEY, AUDIENCE_FIELD, MAX_AUDIENCE_LEN)?;
        Ok(Self {
            private_key_ref,
            signing_alg,
            kid,
            audience,
        })
    }
}

#[cfg(test)]
mod private_key_jwt_config_tests {
    use super::*;

    fn config(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    const BASE: &[(&str, &str)] = &[
        ("token_endpoint", "https://idp.example.com/token"),
        ("client_id_ref", "cred://client-id"),
        ("private_key_ref", "cred://signing-key"),
    ];

    fn with(extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut c = config(BASE);
        c.extend(config(extra));
        c
    }

    #[test]
    fn each_algorithm_parses_and_kid_is_optional() {
        for alg in SigningAlg::ALL {
            let parsed =
                PrivateKeyJwtConfig::parse(Some(&with(&[("signing_alg", alg.as_str())]))).unwrap();
            assert_eq!(parsed.signing_alg, alg);
            assert_eq!(parsed.private_key_ref, "cred://signing-key");
            assert_eq!(parsed.kid, None);
        }
        let parsed = PrivateKeyJwtConfig::parse(Some(&with(&[
            ("signing_alg", "ES256"),
            ("kid", "key-2026-11"),
            ("audience", "https://idp.example.com"),
        ])))
        .unwrap();
        assert_eq!(parsed.kid.as_deref(), Some("key-2026-11"));
        assert_eq!(parsed.audience.as_deref(), Some("https://idp.example.com"));
        let mut discovery = with(&[("signing_alg", "ES256")]);
        discovery.remove("token_endpoint");
        discovery.insert("issuer_url".into(), "https://idp.example.com".into());
        assert!(PrivateKeyJwtConfig::parse(Some(&discovery)).is_ok());
    }

    /// The length limits count characters, as JSON Schema `maxLength` does,
    /// not UTF-8 bytes.
    #[test]
    fn kid_and_audience_limits_count_characters() {
        for (key, field, max) in [
            ("kid", KID_FIELD, MAX_KID_LEN),
            ("audience", AUDIENCE_FIELD, MAX_AUDIENCE_LEN),
        ] {
            // Three UTF-8 bytes per character: over the limit in bytes.
            let at_limit = "\u{20ac}".repeat(max);
            assert!(at_limit.len() > max);
            let parsed = PrivateKeyJwtConfig::parse(Some(&with(&[
                ("signing_alg", "ES256"),
                (key, &at_limit),
            ])))
            .unwrap();
            let value = if key == "kid" {
                parsed.kid
            } else {
                parsed.audience
            };
            assert_eq!(value.as_deref(), Some(at_limit.as_str()));

            let over = "\u{20ac}".repeat(max + 1);
            let err =
                PrivateKeyJwtConfig::parse(Some(&with(&[("signing_alg", "ES256"), (key, &over)])))
                    .unwrap_err();
            assert_eq!(
                (err.field, err.reason),
                (field, oagw_sdk::field::INVALID_VALUE)
            );
        }
    }

    #[test]
    fn each_violation_names_its_field_and_reason() {
        let long_kid = "k".repeat(MAX_KID_LEN + 1);
        let long_audience = "a".repeat(MAX_AUDIENCE_LEN + 1);
        /// The config, then the field and reason the error names.
        type Case = (HashMap<String, String>, &'static str, &'static str);
        let cases: Vec<Case> = vec![
            (
                with(&[("signing_alg", "ES256"), ("client_secret_ref", "cred://s")]),
                CLIENT_SECRET_REF_FIELD,
                oagw_sdk::field::VALIDATION,
            ),
            (
                {
                    let mut c = with(&[("signing_alg", "ES256")]);
                    c.remove("private_key_ref");
                    c
                },
                PRIVATE_KEY_REF_FIELD,
                oagw_sdk::field::REQUIRED,
            ),
            (
                {
                    let mut c = with(&[("signing_alg", "ES256")]);
                    c.remove("client_id_ref");
                    c
                },
                CLIENT_ID_REF_FIELD,
                oagw_sdk::field::REQUIRED,
            ),
            (with(&[]), SIGNING_ALG_FIELD, oagw_sdk::field::REQUIRED),
            (
                with(&[("signing_alg", "HS256")]),
                SIGNING_ALG_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                with(&[("signing_alg", "es256")]),
                SIGNING_ALG_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                with(&[("signing_alg", "ES256"), ("kid", "")]),
                KID_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                with(&[("signing_alg", "ES256"), ("kid", &long_kid)]),
                KID_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                with(&[("signing_alg", "ES256"), ("kid", "a\nb")]),
                KID_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                with(&[("signing_alg", "ES256"), ("audience", "")]),
                AUDIENCE_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                with(&[("signing_alg", "ES256"), ("audience", &long_audience)]),
                AUDIENCE_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                with(&[("signing_alg", "ES256"), ("audience", "https://a\tb")]),
                AUDIENCE_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                {
                    let mut c = with(&[("signing_alg", "ES256")]);
                    c.remove("token_endpoint");
                    c
                },
                TOKEN_ENDPOINT_FIELD,
                oagw_sdk::field::REQUIRED,
            ),
            (
                with(&[
                    ("signing_alg", "ES256"),
                    ("issuer_url", "https://idp.example.com"),
                ]),
                ISSUER_URL_FIELD,
                oagw_sdk::field::VALIDATION,
            ),
            (
                with(&[("signing_alg", "ES256"), ("token_endpoint", "/token")]),
                TOKEN_ENDPOINT_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                {
                    let mut c = with(&[("signing_alg", "ES256")]);
                    c.remove("token_endpoint");
                    c.insert("issuer_url".into(), "idp.example.com".into());
                    c
                },
                ISSUER_URL_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
        ];
        for (config, field, reason) in cases {
            let err = PrivateKeyJwtConfig::parse(Some(&config)).unwrap_err();
            assert_eq!((err.field, err.reason), (field, reason), "{config:?}");
            assert!(err.detail.starts_with(field), "{}", err.detail);
            assert!(
                !err.detail.contains("signing-key") && !err.detail.contains("cred://"),
                "never quotes a reference: {}",
                err.detail
            );
        }
        assert_eq!(
            PrivateKeyJwtConfig::parse(None).unwrap_err().field,
            TOKEN_ENDPOINT_FIELD
        );
    }

    #[test]
    fn unknown_algorithm_lists_the_allowed_ones() {
        let err = PrivateKeyJwtConfig::parse(Some(&with(&[("signing_alg", "ES512")]))).unwrap_err();
        assert_eq!(
            err.detail,
            "auth.config.signing_alg: must be one of 'ES256', 'RS256', 'PS256'"
        );
    }
}

#[cfg(test)]
mod api_key_config_tests {
    use super::*;

    fn config(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn api_key_type() -> &'static str {
        credstore_sdk::SECRET_TYPE_CATALOG[1].gts_id
    }

    #[test]
    fn config_mode_needs_header_and_secret_ref() {
        let parsed = ApiKeyAuthConfig::parse(Some(&config(&[
            ("header", "Authorization"),
            ("prefix", "Bearer "),
            ("secret_ref", "cred://openai"),
        ])))
        .unwrap();
        assert_eq!(parsed.mode, CredentialMode::Config);
        assert_eq!(parsed.header, "authorization", "lowercased");
        assert_eq!(parsed.prefix, "Bearer ");
        assert_eq!(
            parsed.secret_ref.unwrap().as_ref(),
            "openai",
            "scheme stripped"
        );
        assert!(parsed.request_secret_types.is_none());

        let err = ApiKeyAuthConfig::parse(Some(&config(&[("header", "x-api-key")])))
            .err()
            .unwrap();
        assert_eq!(
            (err.field, err.reason),
            (SECRET_REF_FIELD, oagw_sdk::field::REQUIRED)
        );
        let err = ApiKeyAuthConfig::parse(None).err().unwrap();
        assert_eq!(
            (err.field, err.reason),
            (HEADER_FIELD, oagw_sdk::field::REQUIRED)
        );
    }

    #[test]
    fn request_ref_mode_makes_secret_ref_optional_and_allows_types() {
        let types = format!("{}, {}", api_key_type(), api_key_type());
        let parsed = ApiKeyAuthConfig::parse(Some(&config(&[
            ("credential_mode", "request_ref"),
            ("header", "x-api-key"),
            ("request_secret_types", &types),
        ])))
        .unwrap();
        assert_eq!(parsed.mode, CredentialMode::RequestRef);
        assert!(parsed.secret_ref.is_none());
        assert_eq!(parsed.prefix, "");
        assert_eq!(parsed.request_secret_types.unwrap().len(), 2);
    }

    #[test]
    fn each_violation_names_its_field_and_reason() {
        /// The config entries, then the field and reason the error names.
        type Case = (
            &'static [(&'static str, &'static str)],
            &'static str,
            &'static str,
        );
        let cases: [Case; 6] = [
            (
                &[("credential_mode", "header_ref"), ("header", "a")],
                CREDENTIAL_MODE_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                &[("header", "bad header"), ("secret_ref", "k")],
                HEADER_FIELD,
                oagw_sdk::field::INVALID_VALUE,
            ),
            (
                &[("header", "a"), ("secret_ref", "not a ref")],
                SECRET_REF_FIELD,
                oagw_sdk::field::VALIDATION,
            ),
            (
                &[
                    ("header", "a"),
                    ("secret_ref", "k"),
                    ("request_secret_types", "x"),
                ],
                REQUEST_SECRET_TYPES_FIELD,
                oagw_sdk::field::VALIDATION,
            ),
            (
                &[
                    ("credential_mode", "request_ref"),
                    ("header", "a"),
                    ("request_secret_types", "not-gts"),
                ],
                REQUEST_SECRET_TYPES_FIELD,
                oagw_sdk::field::INVALID_GTS_FORMAT,
            ),
            (
                &[
                    ("credential_mode", "request_ref"),
                    ("header", "a"),
                    ("request_secret_types", ","),
                ],
                REQUEST_SECRET_TYPES_FIELD,
                oagw_sdk::field::INVALID_GTS_FORMAT,
            ),
        ];
        for (entries, field, reason) in cases {
            let err = ApiKeyAuthConfig::parse(Some(&config(entries)))
                .err()
                .unwrap();
            assert_eq!((err.field, err.reason), (field, reason), "{entries:?}");
            assert!(
                !err.detail.contains("not a ref"),
                "never quotes a reference"
            );
        }
    }

    /// Rules newer than stored rows are write-only: `parse` (also run on
    /// every request) accepts them, `check_write_policy` refuses them.
    #[test]
    fn write_policy_is_separate_from_parse() {
        for (entries, field) in [
            (&[("header", "Host"), ("secret_ref", "k")][..], HEADER_FIELD),
            (
                &[("header", "X-Forwarded-For"), ("secret_ref", "k")][..],
                HEADER_FIELD,
            ),
            (
                &[("header", "a"), ("secret_ref", "k"), ("prefix", "Bearer\n")][..],
                PREFIX_FIELD,
            ),
        ] {
            let parsed = ApiKeyAuthConfig::parse(Some(&config(entries))).unwrap();
            let err = parsed.check_write_policy().err().unwrap();
            assert_eq!(
                (err.field, err.reason),
                (field, oagw_sdk::field::INVALID_VALUE),
                "{entries:?}"
            );
        }
        let long = "p".repeat(MAX_PREFIX_LEN + 1);
        let parsed = ApiKeyAuthConfig::parse(Some(&config(&[
            ("header", "a"),
            ("secret_ref", "k"),
            ("prefix", &long),
        ])))
        .unwrap();
        assert_eq!(
            parsed.check_write_policy().err().unwrap().field,
            PREFIX_FIELD
        );
        let parsed = ApiKeyAuthConfig::parse(Some(&config(&[
            ("header", "authorization"),
            ("prefix", "Bearer "),
            ("secret_ref", "k"),
        ])))
        .unwrap();
        assert!(parsed.check_write_policy().is_ok());
    }

    #[test]
    fn credential_ref_scheme_is_optional() {
        assert_eq!(parse_credential_ref("cred://k").unwrap().as_ref(), "k");
        assert_eq!(parse_credential_ref("k").unwrap().as_ref(), "k");
        assert!(parse_credential_ref("cred://").is_err());
    }
}

#[cfg(test)]
mod oauth_endpoint_tests {
    use super::*;
    use crate::domain::ssrf::{SsrfGuard, SsrfPolicy};

    fn guard() -> SsrfGuard {
        SsrfGuard::from_config(&SsrfPolicy::default()).unwrap()
    }

    fn check(key: &str, url: &str, guard: &SsrfGuard, allow_http: bool) -> Result<(), String> {
        let config = HashMap::from([(key.to_owned(), url.to_owned())]);
        check_oauth_endpoint(Some(&config), guard, allow_http).map_err(|e| {
            assert_eq!(e.field, format!("auth.config.{key}"));
            e.detail
        })
    }

    #[test]
    fn a_public_https_url_passes() {
        for key in [TOKEN_ENDPOINT_KEY, ISSUER_URL_KEY] {
            check(
                key,
                "https://login.example.com/oauth/token",
                &guard(),
                false,
            )
            .unwrap();
        }
    }

    #[test]
    fn plaintext_needs_the_gear_to_allow_it() {
        let url = "http://login.example.com/token";
        let detail = check(TOKEN_ENDPOINT_KEY, url, &guard(), false).unwrap_err();
        assert!(detail.contains("https://"), "{detail}");
        check(TOKEN_ENDPOINT_KEY, url, &guard(), true).unwrap();
        // Another scheme is refused either way.
        check(
            TOKEN_ENDPOINT_KEY,
            "ftp://login.example.com/token",
            &guard(),
            true,
        )
        .unwrap_err();
    }

    #[test]
    fn internal_targets_are_refused_for_both_keys() {
        for key in [TOKEN_ENDPOINT_KEY, ISSUER_URL_KEY] {
            for url in [
                "https://127.0.0.1/token",
                "https://169.254.169.254/latest/meta-data",
                "https://10.1.2.3/token",
                "https://[::1]/token",
                "https://[::ffff:127.0.0.1]/token",
                "https://localhost/token",
                // Forms the URL parser folds into an IPv4 address.
                "https://2130706433/token",
                "https://0x7f.1/token",
            ] {
                let detail = check(key, url, &guard(), false).unwrap_err();
                assert!(detail.contains("SSRF"), "{key} {url}: {detail}");
            }
        }
    }

    #[test]
    fn the_policy_exemptions_and_additions_apply() {
        let policy = SsrfGuard::from_config(&SsrfPolicy {
            allow_cidrs: vec!["10.0.5.20/32".into()],
            extra_deny_hostnames: vec![".corp.example".into()],
            ..Default::default()
        })
        .unwrap();
        check(
            TOKEN_ENDPOINT_KEY,
            "https://10.0.5.20/token",
            &policy,
            false,
        )
        .unwrap();
        check(
            TOKEN_ENDPOINT_KEY,
            "https://idp.corp.example/token",
            &policy,
            false,
        )
        .unwrap_err();
        // A guard that is off refuses nothing, but the scheme rule stays.
        let off = SsrfGuard::disabled();
        check(TOKEN_ENDPOINT_KEY, "https://127.0.0.1/token", &off, false).unwrap();
        check(TOKEN_ENDPOINT_KEY, "http://127.0.0.1/token", &off, false).unwrap_err();
    }

    #[test]
    fn credentials_in_the_url_are_refused() {
        let detail = check(
            TOKEN_ENDPOINT_KEY,
            "https://user:pw@login.example.com/token",
            &guard(),
            false,
        )
        .unwrap_err();
        assert!(
            detail.contains("credentials") && !detail.contains("pw"),
            "{detail}"
        );
    }

    #[test]
    fn an_absent_url_is_not_this_checks_concern() {
        check_oauth_endpoint(None, &guard(), false).unwrap();
        check_oauth_endpoint(Some(&HashMap::new()), &guard(), false).unwrap();
        // Both set: each is checked, the plugin refuses the pair.
        let both = HashMap::from([
            (
                TOKEN_ENDPOINT_KEY.to_owned(),
                "https://a.example/t".to_owned(),
            ),
            (ISSUER_URL_KEY.to_owned(), "https://127.0.0.1".to_owned()),
        ]);
        let err = check_oauth_endpoint(Some(&both), &guard(), false).unwrap_err();
        assert_eq!(err.field, ISSUER_URL_FIELD);
    }
}
