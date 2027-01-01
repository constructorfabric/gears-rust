use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::Duration;

use oagw_sdk::plugin::{
    CredentialError, CredentialErrorKind, CredentialReader, PluginCall, SigningBody, SigningRequest,
};
use uuid::Uuid;

use super::super::IssuedToken;
use super::*;

/// What an exchange returns instead of a fresh token.
type Answer = fn() -> Result<String, PluginError>;

/// What a token request asked for: endpoint, service, scope, credentials.
type Asked = (String, Option<String>, Option<String>, String);

/// Issues `tok-1`, `tok-2`, … and records what each request asked for.
struct Issuer {
    lifetime: Duration,
    answer: Option<Answer>,
    requests: Mutex<Vec<Asked>>,
}

#[async_trait]
impl TokenClient for Issuer {
    async fn fetch(&self, request: TokenRequest<'_>) -> Result<IssuedToken, PluginError> {
        let count = {
            let mut requests = self.requests.lock().unwrap();
            requests.push((
                request.endpoint.to_string(),
                request.service.map(str::to_owned),
                request.scope.map(str::to_owned),
                request.authorization.to_owned(),
            ));
            requests.len()
        };
        let token = match self.answer {
            Some(answer) => answer()?,
            None => format!("tok-{count}"),
        };
        Ok(IssuedToken {
            token: Zeroizing::new(token),
            lifetime: self.lifetime,
        })
    }
}

/// The caller's secrets; `None` when it may not read them.
struct Secrets(Option<(&'static [u8], &'static [u8])>);

#[async_trait]
impl CredentialReader for Secrets {
    async fn read(&self, key: CredentialKey) -> Result<Credential, CredentialError> {
        let (username, password) = self.0.ok_or(CredentialError::new(
            key,
            CredentialErrorKind::NotAccessible,
            "not found",
        ))?;
        let value = if key == USERNAME { username } else { password };
        Ok(Credential::new(Zeroizing::new(value.to_vec())))
    }
}

const SECRETS: Secrets = Secrets(Some((b"Aladdin", b"open sesame")));

struct Fx {
    plugin: OciRegistryAuth,
    issuer: Arc<Issuer>,
    config: HashMap<String, String>,
}

impl Fx {
    fn new(lifetime: Duration, answer: Option<Answer>) -> Self {
        let issuer = Arc::new(Issuer {
            lifetime,
            answer,
            requests: Mutex::default(),
        });
        let hosts = TokenHosts::parse(&["auth.example.com".to_owned()]).unwrap();
        let cache = TokenCache::new(NonZeroUsize::new(10).unwrap(), Duration::from_hours(1));
        Self {
            plugin: OciRegistryAuth::new(hosts, issuer.clone(), cache),
            issuer,
            config: [
                ("token_endpoint", "https://auth.example.com/token"),
                ("service", "registry.example.com"),
                ("username_ref", "cred://user"),
                ("password_ref", "cred://pass"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into(),
        }
    }

    fn issuing() -> Self {
        Self::new(Duration::from_mins(5), None)
    }

    /// The header value `sign` sets for `tenant`'s request.
    async fn sign_as(
        &self,
        tenant: u128,
        secrets: &Secrets,
        method: &str,
        path: &str,
    ) -> Result<String, PluginError> {
        let call = PluginCall::new(Uuid::from_u128(tenant), Uuid::nil(), &self.config, secrets);
        let mut request = SigningRequest::new(method, "https", "registry.example.com", 443, path);
        // The registry's own headers must not matter.
        request.headers = vec![(
            "www-authenticate".into(),
            b"Bearer realm=\"https://evil.example.com/token\"".to_vec(),
        )];
        request.body = SigningBody::Streamed;
        let output = self
            .plugin
            .sign(&SigningContext::new(call, request))
            .await?;
        assert_eq!(output.set_headers.len(), 1);
        assert_eq!(output.set_headers[0].0, "authorization");
        Ok(String::from_utf8(output.set_headers[0].1.clone()).unwrap())
    }

    async fn pull(&self, repository: &str) -> Result<String, PluginError> {
        let path = format!("/v2/{repository}/manifests/latest");
        self.sign_as(1, &SECRETS, "GET", &path).await
    }

    fn requests(&self) -> usize {
        self.issuer.requests.lock().unwrap().len()
    }
}

#[tokio::test]
async fn a_request_gets_a_token_for_its_repository() {
    let fx = Fx::issuing();

    assert_eq!(fx.pull("library/alpine").await.unwrap(), "Bearer tok-1");

    let requests = fx.issuer.requests.lock().unwrap().clone();
    assert_eq!(
        requests,
        [(
            "https://auth.example.com/token".to_owned(),
            Some("registry.example.com".to_owned()),
            Some("repository:library/alpine:pull".to_owned()),
            "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==".to_owned(),
        )]
    );
}

/// The signing phase only, and a streamed layer upload stays streamed.
#[tokio::test]
async fn the_plugin_signs_without_the_body() {
    let fx = Fx::issuing();
    assert!(fx.plugin.signs());
    assert!(!fx.plugin.signs_body(&fx.config, None));
    assert_eq!(fx.plugin.credential_keys(), [USERNAME, PASSWORD]);
    let call = PluginCall::new(Uuid::nil(), Uuid::nil(), &fx.config, &SECRETS);
    let mut ctx = AuthContext::new(call);
    fx.plugin.authenticate(&mut ctx).await.unwrap();
    assert!(ctx.into_set_headers().is_empty());
    assert_eq!(fx.requests(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_token_is_reused_until_shortly_before_it_expires() {
    let fx = Fx::issuing();
    assert_eq!(fx.pull("a").await.unwrap(), "Bearer tok-1");
    tokio::time::advance(Duration::from_secs(269)).await;
    assert_eq!(fx.pull("a").await.unwrap(), "Bearer tok-1");
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(fx.pull("a").await.unwrap(), "Bearer tok-2");
}

/// Another repository, action, tenant or password means another token.
#[tokio::test]
async fn a_token_is_not_shared_across_access_tenants_or_credentials() {
    let fx = Fx::issuing();
    let path = "/v2/a/manifests/latest";
    let rotated = Secrets(Some((b"Aladdin", b"rotated")));

    assert_eq!(fx.pull("a").await.unwrap(), "Bearer tok-1");
    assert_eq!(fx.pull("b").await.unwrap(), "Bearer tok-2");
    let push = fx.sign_as(1, &SECRETS, "PUT", path).await.unwrap();
    assert_eq!(push, "Bearer tok-3");
    let other_tenant = fx.sign_as(2, &SECRETS, "GET", path).await.unwrap();
    assert_eq!(other_tenant, "Bearer tok-4");
    let other_password = fx.sign_as(1, &rotated, "GET", path).await.unwrap();
    assert_eq!(other_password, "Bearer tok-5");
    assert_eq!(fx.pull("a").await.unwrap(), "Bearer tok-1");
}

/// A cached token does not outlive the caller's access to the secrets.
#[tokio::test]
async fn a_caller_without_the_secrets_gets_no_cached_token() {
    let fx = Fx::issuing();
    fx.pull("a").await.unwrap();
    let err = fx
        .sign_as(1, &Secrets(None), "GET", "/v2/a/manifests/latest")
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Credential(_)), "{err:?}");
}

/// A failed exchange is not remembered, and its error is passed on.
#[tokio::test]
async fn a_failed_exchange_fails_the_request() {
    let fx = Fx::new(
        Duration::from_mins(5),
        Some(|| Err(PluginError::Rejected("denied"))),
    );
    for _ in 0..2 {
        assert_eq!(fx.pull("a").await, Err(PluginError::Rejected("denied")));
    }
    assert_eq!(fx.requests(), 2);
}

#[tokio::test]
async fn a_token_that_is_not_a_bearer_token_is_refused() {
    for answer in [
        (|| Ok(String::new())) as Answer,
        || Ok("a\r\nx-injected: 1".into()),
        || Ok("two words".into()),
        || Ok("===".into()),
    ] {
        let fx = Fx::new(Duration::from_mins(5), Some(answer));
        let err = fx.pull("a").await.unwrap_err();
        assert!(
            matches!(err, PluginError::InvalidTokenResponse(_)),
            "{err:?}"
        );
    }
}

/// Nothing is sent to the endpoint when the request, the config or the
/// secrets cannot be used.
#[tokio::test]
async fn unusable_input_makes_no_token_request() {
    let mut fx = Fx::issuing();
    let path = "/v2/a/manifests/latest";
    for secrets in [
        Secrets(Some((b"a:b", b"pw"))),
        Secrets(Some((b"user", b"pw\n"))),
        Secrets(Some((b"us\0er", b"pw"))),
        Secrets(Some((b"\xff", b"pw"))),
    ] {
        let err = fx.sign_as(1, &secrets, "GET", path).await.unwrap_err();
        assert!(matches!(err, PluginError::InvalidConfig(_)), "{err:?}");
    }
    for path in ["/v2/_catalog", "/token", "/v2/A/manifests/latest"] {
        let err = fx.sign_as(1, &SECRETS, "GET", path).await.unwrap_err();
        assert!(matches!(err, PluginError::InvalidRequest { .. }), "{err:?}");
    }
    // Stored before the operator took the host off the allowlist.
    fx.config.insert(
        "token_endpoint".into(),
        "https://old.example.com/token".into(),
    );
    let err = fx.pull("a").await.unwrap_err();
    assert!(matches!(err, PluginError::InvalidConfig(_)), "{err:?}");
    assert_eq!(fx.requests(), 0);
}

/// Without access to the source repository a registry refuses a mount, so
/// it goes out as a normal upload, with a new token and a cached one.
#[tokio::test]
async fn a_mount_becomes_a_normal_upload() {
    let fx = Fx::issuing();
    for (method, query, expected) in [
        ("POST", Some("mount=sha256:abc&from=b"), QueryChange::Remove),
        ("POST", Some("mount=sha256:abc&from=b"), QueryChange::Remove),
        (
            "POST",
            Some("a=%2f&fr%6fm=b&digest=sha256:abc"),
            QueryChange::Replace("a=%2f&digest=sha256:abc".into()),
        ),
        ("POST", Some("digest=sha256:abc"), QueryChange::Keep),
        ("POST", None, QueryChange::Keep),
        ("PUT", Some("from=b"), QueryChange::Keep),
    ] {
        let call = PluginCall::new(Uuid::nil(), Uuid::nil(), &fx.config, &SECRETS);
        let path = "/v2/a/blobs/uploads/";
        let mut request = SigningRequest::new(method, "https", "registry.example.com", 443, path);
        request.query = query.map(str::to_owned);
        let output = fx
            .plugin
            .sign(&SigningContext::new(call, request))
            .await
            .unwrap();
        assert!(output.query == expected, "{method} {query:?}");
        assert_eq!(output.set_headers.len(), 1);
    }
    let scope = Some("repository:a:pull,push".to_owned());
    assert!(
        fx.issuer
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.2 == scope)
    );
    assert_eq!(fx.requests(), 1);
}
