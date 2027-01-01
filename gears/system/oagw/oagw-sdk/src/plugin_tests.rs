use super::*;

const KEY: CredentialKey = CredentialKey::new("auth.config.username_ref");

struct Fixed;

#[async_trait]
impl CredentialReader for Fixed {
    async fn read(&self, key: CredentialKey) -> Result<Credential, CredentialError> {
        assert_eq!(key, KEY);
        Ok(Credential::new(Zeroizing::new(b"hunter2".to_vec())))
    }
}

#[test]
fn a_credential_key_is_the_config_key_of_its_field() {
    assert_eq!(KEY.field(), "auth.config.username_ref");
    assert_eq!(KEY.key(), "username_ref");
    for bad in ["", "username_ref", "auth.config.", "auth_config.key"] {
        assert!(!is_config_field(bad), "{bad}");
    }
}

#[test]
#[should_panic(expected = "a credential key is")]
fn a_field_outside_auth_config_is_refused() {
    let _ = CredentialKey::new("server.endpoints");
}

#[tokio::test]
async fn contexts_read_through_the_reader_and_name_the_caller() {
    let config = HashMap::from([("k".to_owned(), "v".to_owned())]);
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let call = PluginCall::new(tenant, subject, &config, &Fixed);

    let mut auth = AuthContext::new(call);
    assert_eq!((auth.tenant_id(), auth.subject_id()), (tenant, subject));
    assert_eq!(auth.config()["k"], "v");
    let secret = auth.credential(KEY).await.unwrap();
    assert_eq!(secret.as_bytes(), b"hunter2");
    auth.set_header("authorization", "Bearer t");
    assert_eq!(
        auth.into_set_headers(),
        [("authorization".to_owned(), "Bearer t".to_owned())]
    );

    let sign = SigningContext::new(call, SigningRequest::new("GET", "https", "h", 443, "/p"));
    assert_eq!(sign.tenant_id(), tenant);
    assert_eq!(sign.request().path, "/p");
    assert!(sign.credential(KEY).await.is_ok());
}

/// `Debug` of everything that can hold a secret shows none.
#[test]
fn debug_hides_secrets() {
    let out = SigningOutput::default()
        .with_header("authorization", "Bearer hunter2")
        .with_query(QueryChange::Replace("sig=hunter2".into()));
    let secret = Credential::new(Zeroizing::new(b"hunter2".to_vec()));
    let debug = format!("{out:?} {secret:?}");
    assert!(debug.contains("authorization"), "{debug}");
    assert!(!debug.contains("hunter2"), "{debug}");
}

#[test]
fn a_credential_error_names_the_field_only() {
    let error = CredentialError::new(KEY, CredentialErrorKind::NotAccessible, "secret not found")
        .with_retry_after(Some(Duration::from_secs(3)));
    assert_eq!(error.retry_after(), Some(Duration::from_secs(3)));
    assert_eq!(
        PluginError::from(error).to_string(),
        "auth.config.username_ref: secret not found"
    );
}

/// The plugin schema is this crate's only declaration; the OAGW gear
/// publishes it with its own.
#[test]
fn the_sdk_declares_the_auth_plugin_schema() {
    let declared = crate::gts_declarations();
    let ids: Vec<&str> = declared.iter().map(|(id, _)| id.as_ref()).collect();
    assert_eq!(ids, [crate::gts::AUTH_PLUGIN_SCHEMA]);
}
