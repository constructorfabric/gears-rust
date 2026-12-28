//! Single-pass expansion of `${VAR}` and `${VAR:-default}` placeholders from environment
//! variables.

use std::sync::LazyLock;

use regex::Regex;

/// Error returned by [`expand_env_vars`].
#[derive(Debug)]
pub enum ExpandVarsError {
    /// An environment variable referenced by the input is missing or contains invalid Unicode.
    ///
    /// The value of a variable can be a secret, so a `NotUnicode` source is always empty and
    /// does not hold the value.
    Var {
        name: String,
        source: std::env::VarError,
    },
    /// The internal regex failed to compile (should never happen with a literal pattern).
    Regex(String),
}

impl std::fmt::Display for ExpandVarsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The text of `std` quotes the value, which is left out here: it would
            // read as an empty variable.
            Self::Var {
                name,
                source: std::env::VarError::NotUnicode(_),
            } => write!(f, "environment variable '{name}' is not valid unicode"),
            Self::Var { name, source } => {
                write!(f, "environment variable '{name}': {source}")
            }
            Self::Regex(msg) => write!(f, "env expansion regex error: {msg}"),
        }
    }
}

impl std::error::Error for ExpandVarsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Var { source, .. } => Some(source),
            Self::Regex(_) => None,
        }
    }
}

/// Expand `${VAR_NAME}` and `${VAR_NAME:-default}` placeholders in `input` with values
/// from the environment.
///
/// - `${VAR}` — replaced with the value of `VAR`; **errors** if the variable is not set.
/// - `${VAR:-value}` — replaced with the value of `VAR`, or `value` if the variable is
///   not set. An empty default (`${VAR:-}`) is allowed and expands to the empty string.
///   Default values must not contain `}` (nested `${…}` placeholders are not supported).
/// - If a variable is set but empty, its (empty) value is always used regardless of any
///   default.
///
/// Uses single-pass `Regex::replace_all` so that values themselves containing
/// `${...}` are **not** re-expanded.  Fails on the first unresolvable variable
/// that has no default.
///
/// # Errors
///
/// Returns [`ExpandVarsError::Var`] if a referenced environment variable is missing
/// and no default value was provided.
pub fn expand_env_vars(input: &str) -> Result<String, ExpandVarsError> {
    static RE: LazyLock<Result<Regex, String>> = LazyLock::new(|| {
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-((?:[^}])*))?\}").map_err(|e| e.to_string())
    });
    let re = RE.as_ref().map_err(|e| ExpandVarsError::Regex(e.clone()))?;

    let mut err: Option<ExpandVarsError> = None;
    let result = re.replace_all(input, |caps: &regex::Captures| {
        if err.is_some() {
            return String::new();
        }
        let name = &caps[1];
        match std::env::var(name) {
            Ok(val) => val,
            Err(e) => {
                if matches!(&e, std::env::VarError::NotPresent)
                    && let Some(default) = caps.get(2)
                {
                    return default.as_str().to_owned();
                }
                // The error of `std` contains the value, which can be a secret.
                let e = if matches!(e, std::env::VarError::NotUnicode(_)) {
                    std::env::VarError::NotUnicode(std::ffi::OsString::new())
                } else {
                    e
                };
                err = Some(ExpandVarsError::Var {
                    name: name.to_owned(),
                    source: e,
                });
                String::new()
            }
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    Ok(result.into_owned())
}

/// Trait for types whose `String` fields can be expanded from environment variables.
///
/// Typically derived via `#[derive(ExpandVars)]` from `toolkit-macros`.
/// Fields marked with `#[expand_vars]` will have `${VAR}` placeholders
/// replaced with the corresponding environment variable values.
///
/// # Errors
///
/// Returns [`ExpandVarsError`] if a referenced environment variable is missing
/// or contains invalid Unicode.
pub trait ExpandVars {
    /// Expand `${VAR}` placeholders in marked fields from environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`ExpandVarsError`] if a referenced environment variable is missing
    /// or contains invalid Unicode.
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError>;
}

impl ExpandVars for String {
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        *self = expand_env_vars(self)?;
        Ok(())
    }
}

impl<T: ExpandVars> ExpandVars for Option<T> {
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        if let Some(inner) = self {
            inner.expand_vars()?;
        }
        Ok(())
    }
}

impl<T: ExpandVars> ExpandVars for Vec<T> {
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        for item in self {
            item.expand_vars()?;
        }
        Ok(())
    }
}

impl<K, V: ExpandVars, S: std::hash::BuildHasher> ExpandVars
    for std::collections::HashMap<K, V, S>
{
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        for val in self.values_mut() {
            val.expand_vars()?;
        }
        Ok(())
    }
}

impl ExpandVars for secrecy::SecretString {
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        use secrecy::ExposeSecret;
        let expanded = expand_env_vars(self.expose_secret())?;
        *self = secrecy::SecretString::from(expanded);
        Ok(())
    }
}

#[cfg(feature = "data-classification")]
impl ExpandVars for toolkit_data_classification::SecretString {
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        *self = expand_env_vars(self.expose())?.into();
        Ok(())
    }
}

#[cfg(feature = "data-classification")]
impl ExpandVars for toolkit_data_classification::PiiString {
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        *self = expand_env_vars(self.expose())?.into();
        Ok(())
    }
}

/// A field that is written with its value is expanded like the type inside, so a
/// config can be expanded and then serialized, for example to merge or to store it.
#[cfg(feature = "data-classification")]
impl<T: ExpandVars> ExpandVars for toolkit_data_classification::Exposed<T> {
    fn expand_vars(&mut self) -> Result<(), ExpandVarsError> {
        self.0.expand_vars()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_when_no_placeholders() {
        let result = expand_env_vars("plain string without vars").unwrap();
        assert_eq!(result, "plain string without vars");
    }

    #[test]
    fn single_variable() {
        temp_env::with_vars([("EXPAND_SINGLE", Some("replaced"))], || {
            let result = expand_env_vars("prefix_${EXPAND_SINGLE}_suffix").unwrap();
            assert_eq!(result, "prefix_replaced_suffix");
        });
    }

    #[test]
    fn multiple_variables() {
        temp_env::with_vars(
            [
                ("EXPAND_HOST", Some("localhost")),
                ("EXPAND_PORT", Some("5432")),
            ],
            || {
                let result = expand_env_vars("${EXPAND_HOST}:${EXPAND_PORT}").unwrap();
                assert_eq!(result, "localhost:5432");
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_variable_that_is_not_unicode_is_reported_without_its_value() {
        use std::os::unix::ffi::OsStringExt;

        let value = std::ffi::OsString::from_vec(b"s3cr3t\xff".to_vec());
        temp_env::with_vars([("EXPAND_NOT_UNICODE", Some(value))], || {
            let err = expand_env_vars("${EXPAND_NOT_UNICODE}").unwrap_err();
            assert_eq!(
                err.to_string(),
                "environment variable 'EXPAND_NOT_UNICODE' is not valid unicode"
            );
            assert!(!format!("{err:?}").contains("s3cr3t"));
        });
    }

    #[test]
    fn missing_var_returns_error_with_name() {
        temp_env::with_vars([("EXPAND_MISSING_CANARY", None::<&str>)], || {
            let err = expand_env_vars("${EXPAND_MISSING_CANARY}").unwrap_err();
            assert!(
                matches!(&err, ExpandVarsError::Var { name, .. } if name == "EXPAND_MISSING_CANARY")
            );
            let msg = err.to_string();
            assert!(
                msg.contains("EXPAND_MISSING_CANARY"),
                "error should contain var name, got: {msg}"
            );
        });
    }

    #[test]
    fn fails_on_first_missing_variable() {
        temp_env::with_vars(
            [
                ("EXPAND_FIRST_MISS", None::<&str>),
                ("EXPAND_SECOND_OK", Some("present")),
            ],
            || {
                let err = expand_env_vars("${EXPAND_FIRST_MISS}_${EXPAND_SECOND_OK}").unwrap_err();
                assert!(
                    matches!(&err, ExpandVarsError::Var { name, .. } if name == "EXPAND_FIRST_MISS")
                );
            },
        );
    }

    #[test]
    fn default_value_used_when_var_missing() {
        temp_env::with_vars([("EXPAND_DEF_MISS", None::<&str>)], || {
            let result = expand_env_vars("${EXPAND_DEF_MISS:-8080}").unwrap();
            assert_eq!(result, "8080");
        });
    }

    #[test]
    fn empty_default_expands_to_empty_string() {
        temp_env::with_vars([("EXPAND_DEF_EMPTY", None::<&str>)], || {
            let result = expand_env_vars("prefix_${EXPAND_DEF_EMPTY:-}_suffix").unwrap();
            assert_eq!(result, "prefix__suffix");
        });
    }

    #[test]
    fn default_ignored_when_var_is_set() {
        temp_env::with_vars([("EXPAND_DEF_SET", Some("actual"))], || {
            let result = expand_env_vars("${EXPAND_DEF_SET:-fallback}").unwrap();
            assert_eq!(result, "actual");
        });
    }

    #[test]
    fn empty_var_uses_empty_value_not_default() {
        temp_env::with_vars([("EXPAND_DEF_EMPTYVAL", Some(""))], || {
            let result = expand_env_vars("${EXPAND_DEF_EMPTYVAL:-fallback}").unwrap();
            assert_eq!(result, "");
        });
    }

    #[test]
    fn no_default_still_errors_on_missing() {
        temp_env::with_vars([("EXPAND_DEF_NODEF", None::<&str>)], || {
            let err = expand_env_vars("${EXPAND_DEF_NODEF}").unwrap_err();
            assert!(
                matches!(&err, ExpandVarsError::Var { name, .. } if name == "EXPAND_DEF_NODEF")
            );
        });
    }

    #[test]
    fn multiple_defaults_in_one_string() {
        temp_env::with_vars(
            [
                ("EXPAND_MULTI_A", None::<&str>),
                ("EXPAND_MULTI_B", Some("set")),
            ],
            || {
                let result =
                    expand_env_vars("${EXPAND_MULTI_A:-alpha}_${EXPAND_MULTI_B:-beta}").unwrap();
                assert_eq!(result, "alpha_set");
            },
        );
    }

    /// Regression: values containing `${...}` must not be re-expanded.
    /// Input `${A}_${B}` with A=`${B}` and B=`val` must yield `${B}_val`, not `val_val`.
    #[test]
    fn no_double_expansion() {
        temp_env::with_vars(
            [
                ("EXPAND_TEST_A", Some("${EXPAND_TEST_B}")),
                ("EXPAND_TEST_B", Some("val")),
            ],
            || {
                let result = expand_env_vars("${EXPAND_TEST_A}_${EXPAND_TEST_B}").unwrap();
                assert_eq!(result, "${EXPAND_TEST_B}_val");
            },
        );
    }

    #[cfg(feature = "data-classification")]
    #[test]
    fn classified_texts_are_expanded_and_stay_hidden() {
        use toolkit_data_classification::{PiiString, SecretString};

        temp_env::with_vars(
            [
                ("EXPAND_CLASSIFIED_SECRET", Some("s3cr3t")),
                ("EXPAND_CLASSIFIED_PII", Some("maria@example.com")),
            ],
            || {
                let mut secret = Some(SecretString::from("${EXPAND_CLASSIFIED_SECRET}"));
                let mut email = vec![PiiString::from("<${EXPAND_CLASSIFIED_PII}>")];
                secret.expand_vars().unwrap();
                email.expand_vars().unwrap();

                assert_eq!(secret.as_ref().unwrap().expose(), "s3cr3t");
                assert_eq!(email[0].expose(), "<maria@example.com>");
                assert_eq!(
                    format!("{secret:?} {email:?}"),
                    "Some([REDACTED]) [[REDACTED]]"
                );
            },
        );
    }

    #[cfg(feature = "data-classification")]
    #[test]
    fn an_exposed_text_is_expanded_like_the_text_inside() {
        use toolkit_data_classification::{Exposed, PiiString, SecretString};

        temp_env::with_vars(
            [
                ("EXPAND_EXPOSED_SECRET", Some("s3cr3t")),
                ("EXPAND_EXPOSED_PII", Some("maria@example.com")),
            ],
            || {
                let mut secret: Option<Exposed<SecretString>> =
                    Some("${EXPAND_EXPOSED_SECRET}".into());
                let mut email: Vec<Exposed<PiiString>> = vec!["<${EXPAND_EXPOSED_PII}>".into()];
                secret.expand_vars().unwrap();
                email.expand_vars().unwrap();

                assert_eq!(secret.as_ref().unwrap().expose(), "s3cr3t");
                assert_eq!(email[0].expose(), "<maria@example.com>");
                assert_eq!(
                    format!("{secret:?} {email:?}"),
                    "Some([REDACTED]) [[REDACTED]]"
                );
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_error_of_an_unreadable_variable_does_not_contain_its_value() {
        use std::os::unix::ffi::OsStrExt;

        let value = std::ffi::OsStr::from_bytes(b"hunter2\xff");
        temp_env::with_var("EXPAND_NOT_UNICODE", Some(value), || {
            let error = expand_env_vars("${EXPAND_NOT_UNICODE}").unwrap_err();
            assert!(error.to_string().contains("EXPAND_NOT_UNICODE"));
            assert!(!format!("{error} {error:?}").contains("hunter2"));
        });
    }

    #[cfg(feature = "data-classification")]
    #[test]
    fn a_missing_variable_leaves_a_classified_text_unchanged() {
        use toolkit_data_classification::SecretString;

        temp_env::with_vars([("EXPAND_CLASSIFIED_MISSING", None::<&str>)], || {
            let mut secret = SecretString::from("${EXPAND_CLASSIFIED_MISSING}");
            let error = secret.expand_vars().unwrap_err();
            assert!(error.to_string().contains("EXPAND_CLASSIFIED_MISSING"));
            assert_eq!(secret.expose(), "${EXPAND_CLASSIFIED_MISSING}");
        });
    }
}
