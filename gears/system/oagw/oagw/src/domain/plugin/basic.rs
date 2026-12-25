//! Configuration of the HTTP Basic auth plugin, parsed once for the write
//! check and the plugin.

use std::collections::HashMap;

use credstore_sdk::SecretRef;
use toolkit_macros::domain_model;

use super::credentials::{AuthConfigError, PASSWORD_REF_KEY, USERNAME_REF_KEY, credential_ref};

/// The field a `username_ref` violation names.
pub const USERNAME_REF_FIELD: &str = oagw_sdk::precondition::USERNAME_REF;
/// The field a `password_ref` violation names.
pub const PASSWORD_REF_FIELD: &str = oagw_sdk::precondition::PASSWORD_REF;

/// The HTTP Basic auth plugin's config. The write check and the plugin both
/// read it through [`Self::parse`].
#[domain_model]
#[derive(Clone)]
pub struct BasicAuthConfig {
    /// Credential reference of the user name (the RFC 7617 user-id).
    pub username_ref: SecretRef,
    /// Credential reference of the password.
    pub password_ref: SecretRef,
}

impl std::fmt::Debug for BasicAuthConfig {
    // The references stay out of logs and errors (F0008).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuthConfig").finish_non_exhaustive()
    }
}

impl BasicAuthConfig {
    /// Parse the plugin's config: `username_ref` and `password_ref`, both
    /// required. Other keys are ignored. What the secrets hold is checked
    /// when a request reads them.
    ///
    /// # Errors
    ///
    /// The first violation, naming its field and never quoting a reference.
    pub fn parse(config: Option<&HashMap<String, String>>) -> Result<Self, AuthConfigError> {
        let required = |key: &str, field: &'static str| {
            let value = config.and_then(|c| c.get(key)).ok_or_else(|| {
                AuthConfigError::new(
                    field,
                    oagw_sdk::field::REQUIRED,
                    format!("{field}: required by the HTTP Basic auth plugin"),
                )
            })?;
            credential_ref(value, field)
        };
        Ok(Self {
            username_ref: required(USERNAME_REF_KEY, USERNAME_REF_FIELD)?,
            password_ref: required(PASSWORD_REF_KEY, PASSWORD_REF_FIELD)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// The `cred://` scheme is optional, other keys are ignored, and `Debug`
    /// shows no reference.
    #[test]
    fn both_references_are_parsed_and_debug_hides_them() {
        let parsed = BasicAuthConfig::parse(Some(&config(&[
            ("username_ref", "cred://legacy-user"),
            ("password_ref", "legacy-pass"),
            ("header", "x-ignored"),
        ])))
        .unwrap();
        assert_eq!(parsed.username_ref.as_ref(), "legacy-user");
        assert_eq!(parsed.password_ref.as_ref(), "legacy-pass");
        assert_eq!(format!("{parsed:?}"), "BasicAuthConfig { .. }");
    }

    #[test]
    fn each_violation_names_its_field_and_never_the_reference() {
        let required = oagw_sdk::field::REQUIRED;
        let validation = oagw_sdk::field::VALIDATION;
        for (entries, field, reason) in [
            (&[][..], USERNAME_REF_FIELD, required),
            (&[("password_ref", "p")][..], USERNAME_REF_FIELD, required),
            (&[("username_ref", "u")][..], PASSWORD_REF_FIELD, required),
            (
                &[("username_ref", "not a ref"), ("password_ref", "p")][..],
                USERNAME_REF_FIELD,
                validation,
            ),
            (
                &[("username_ref", "u"), ("password_ref", "cred://not a ref")][..],
                PASSWORD_REF_FIELD,
                validation,
            ),
        ] {
            let err = BasicAuthConfig::parse(Some(&config(entries))).unwrap_err();
            assert_eq!((err.field, err.reason), (field, reason), "{entries:?}");
            assert!(err.detail.starts_with(field), "{}", err.detail);
            assert!(!err.detail.contains("not a ref"), "{}", err.detail);
        }
        let err = BasicAuthConfig::parse(None).unwrap_err();
        assert_eq!((err.field, err.reason), (USERNAME_REF_FIELD, required));
    }
}
