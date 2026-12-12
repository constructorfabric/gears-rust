#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! S2S cache by token digest through the remote fixture: independent SDK caches ("pods")
//! refreshing against one resolver replica with a held issuance, two replicas, a downstream
//! `401` after the SDK lost its entry, a definitive rejection during a refresh, a gateway
//! failure during a refresh, and the SDK over a backend without a cache.
//!
//! Counts are exact: exchange requests reaching a replica (a counting proxy in front of it,
//! cross-checked with its backend) and token-endpoint POSTs, both awaited through the arrival
//! each announces. Each pod's cache runs on its own controlled time ([`CacheTime`]): moving it
//! past the refresh point and making one call starts the background load; once its arrival is
//! observed, a conditional call for the old token joins that load, a barrier that adds no
//! resolver call. Nothing waits for the real clock. Tokens are compared through booleans only,
//! so a failure never prints one.

mod remote_fixture;

use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::cache::CacheTime;
use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNClientOptions, AuthNResolverApi, AuthNResolverPluginBackend, CachePolicy,
    ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    WireSecurityContext,
};
use remote_fixture::idp::{CLIENT_ID, CLIENT_SECRET, MockIdp};
use remote_fixture::{Backend, Counting, CountingProxy, Directory, Resolver};
use secrecy::SecretString;
use serde_json::json;
use uuid::Uuid;

/// What one exchange answered: a token, a rejection, or anything else.
#[derive(PartialEq, Eq)]
enum Answer {
    Token(String),
    Rejected,
    Failed,
}

impl Answer {
    fn token(&self) -> &str {
        match self {
            Self::Token(token) => token,
            _ => "",
        }
    }

    fn is_token(&self) -> bool {
        matches!(self, Self::Token(_))
    }
}

async fn exchange(api: &Arc<dyn AuthNResolverApi>, request: ClientCredentialsRequest) -> Answer {
    match api
        .exchange_client_credentials(remote_fixture::marker(), request)
        .await
    {
        Ok(ClientCredentialsOutcome::Issued(result)) => result
            .access_token
            .as_ref()
            .map_or(Answer::Failed, |token| {
                Answer::Token(token.expose_secret().to_owned())
            }),
        Ok(ClientCredentialsOutcome::Rejected(_)) => Answer::Rejected,
        _ => Answer::Failed,
    }
}

fn request() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new(CLIENT_ID, CLIENT_SECRET)
}

/// `request()` asking to replace `token`, as after a downstream `401`.
fn replacing(token: &Answer) -> ClientCredentialsRequest {
    request().replacing(&SecretString::from(token.token().to_owned()))
}

const EXCHANGE: &str = "/authn-resolver/v1/exchange-client-credentials";

/// A dedicated resolver replica behind a proxy that counts the requests reaching it; pods
/// resolve the replica through `directory`, which lists the proxy.
struct Replica {
    _resolver: Resolver,
    proxy: CountingProxy,
    directory: Arc<Directory>,
    backend: Arc<Counting>,
}

impl Replica {
    async fn over(backend: Arc<dyn AuthNResolverPluginBackend>) -> Self {
        let backend = Counting::new(backend);
        let behind = Arc::new(Directory::default());
        let resolver = remote_fixture::dedicated(
            Backend::Double(Arc::clone(&backend) as Arc<dyn AuthNResolverPluginBackend>),
            &behind,
        )
        .await;
        let proxy = remote_fixture::counting_proxy(&resolver.base_url).await;
        let directory = Arc::new(Directory::default());
        directory.list(&proxy.base_url);
        Self {
            _resolver: resolver,
            proxy,
            directory,
            backend,
        }
    }

    /// Over its own OIDC backend on `idp`.
    async fn oidc(idp: &MockIdp) -> Self {
        Self::over(idp.plugin(Duration::from_secs(300))).await
    }

    /// Exchange requests that reached the replica, each also counted by its backend.
    fn rpcs(&self) -> usize {
        let rpcs = self.proxy.requests(EXCHANGE);
        assert_eq!(
            rpcs,
            self.backend.exchanges(),
            "every request reached the backend"
        );
        rpcs
    }

    /// Wait until `n` exchange requests passed the proxy and reached the backend.
    async fn until_rpcs(&self, n: usize) {
        self.proxy.until_requests(EXCHANGE, n).await;
        self.backend.until_exchanges(n).await;
    }
}

/// S2S options: the defaults (a 30s margin) and `extra`.
fn options(extra: &serde_json::Value) -> AuthNClientOptions {
    serde_json::from_value(json!({ "cache": { "s2s": extra } })).expect("options")
}

/// A pod: an SDK cache of its own through `directory`, on its own controlled time.
fn pod(
    directory: &Arc<Directory>,
    extra: &serde_json::Value,
) -> (Arc<dyn AuthNResolverApi>, CacheTime) {
    let time = CacheTime::new();
    (
        remote_fixture::resolving_at(directory, &options(extra), &time),
        time,
    )
}

/// An ordinary call that must not wait for a held issuance.
async fn ordinary(pod: &Arc<dyn AuthNResolverApi>) -> Answer {
    tokio::time::timeout(Duration::from_secs(2), exchange(pod, request()))
        .await
        .expect("an ordinary call completes without waiting for the issuance")
}

/// A conditional call for `old` on `pod`, running: it joins the pod's background load and
/// completes with it. Should it start only after the load settled, the SDK still answers
/// without a call: a stored replacement differs from `old`, a rejection is in its backoff
/// window. Either way its completion means the load settled.
fn barrier(pod: &Arc<dyn AuthNResolverApi>, old: &Answer) -> tokio::task::JoinHandle<Answer> {
    let (pod, request) = (Arc::clone(pod), replacing(old));
    tokio::spawn(async move { exchange(&pod, request).await })
}

/// Staggered pods, one replica, a held issuance: both background refreshes reach the
/// resolver with the digest of the same token and share one POST; ordinary callers on
/// both pods keep the current token while the POST is held; one replacement per cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn staggered_pods_share_one_held_replacement() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let replica = Replica::oidc(&idp).await;
    let (pod_a, time_a) = pod(&replica.directory, &json!({}));
    let (pod_b, time_b) = pod(&replica.directory, &json!({}));

    // Pod A loads at its time 0 (reuse 270s: the 300s token minus the margin); pod B 50s
    // later by its clock (reuse 220s), from the plugin's cache.
    let first = exchange(&pod_a, request()).await;
    assert!(first.is_token(), "pod A gets a token");
    time_b.advance(Duration::from_secs(50));
    assert!(
        exchange(&pod_b, request()).await == first,
        "pod B gets the plugin's token"
    );
    assert_eq!((replica.rpcs(), idp.posts()), (2, 1));

    // The next POST is held. Past its refresh point (at most 80% of its reuse) one call on
    // each pod starts a background load; the plugin compares the digest with its token.
    idp.hold();
    time_a.advance(Duration::from_secs(230));
    assert!(
        ordinary(&pod_a).await == first,
        "the call that starts the refresh"
    );
    // Pod A's background POST arrives (and is held) before its barrier starts.
    idp.until_posts(2).await;
    let done_a = barrier(&pod_a, &first);
    time_b.advance(Duration::from_secs(200));
    assert!(
        ordinary(&pod_b).await == first,
        "the call that starts the refresh"
    );
    // Pod B's background call reaches the resolver before its barrier starts.
    replica.until_rpcs(4).await;
    let done_b = barrier(&pod_b, &first);

    for pod in [&pod_a, &pod_b] {
        assert!(
            ordinary(pod).await == first,
            "the current token serves while the POST is held"
        );
    }
    assert_eq!(
        replica.rpcs(),
        4,
        "the two background calls reached the resolver"
    );
    assert_eq!(idp.posts(), 2, "one POST for both background calls");

    idp.release();
    let (replacement_a, replacement_b) = (done_a.await.unwrap(), done_b.await.unwrap());
    assert!(
        replacement_a.is_token() && replacement_a != first && replacement_a == replacement_b,
        "one replacement for both pods"
    );
    for pod in [&pod_a, &pod_b] {
        assert!(
            ordinary(pod).await == replacement_a,
            "each pod stored the replacement"
        );
    }
    assert_eq!(
        replica.rpcs(),
        4,
        "the barriers and the reads added no resolver call"
    );
    assert_eq!(idp.posts(), 2, "one POST in the cycle");
}

/// Two replicas holding the same bearer (the `IdP` repeated it): a `401` on it costs one
/// POST per replica it reaches, shared by concurrent callers there. A replica holding a
/// different, older bearer answers the `401` with that bearer and no POST.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replicas_compare_the_digest_against_their_own_token() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let (replica_a, replica_b) = (Replica::oidc(&idp).await, Replica::oidc(&idp).await);
    let (a, b) = (
        remote_fixture::fixed(&replica_a.proxy.base_url),
        remote_fixture::fixed(&replica_b.proxy.base_url),
    );

    // The same bearer on both replicas.
    idp.repeat(true);
    let shared = exchange(&a, request()).await;
    assert!(shared.is_token());
    assert!(
        exchange(&b, request()).await == shared,
        "the IdP repeated the bearer"
    );
    idp.repeat(false);
    assert_eq!(idp.posts(), 2);

    // A burst of 401s on that bearer at replica B: one POST, one new token.
    let burst: Vec<_> = (0..4)
        .map(|_| {
            let b = Arc::clone(&b);
            let rejected = replacing(&shared);
            tokio::spawn(async move { exchange(&b, rejected).await })
        })
        .collect();
    let mut answers = Vec::new();
    for call in burst {
        answers.push(call.await.unwrap());
    }
    let replacement_b = &answers[0];
    assert!(
        answers.iter().all(|answer| answer == replacement_b)
            && replacement_b.is_token()
            && replacement_b != &shared,
        "every caller at replica B gets the one replacement"
    );
    assert_eq!(idp.posts(), 3, "one POST at replica B");

    // Replica A still holds the shared bearer: a 401 on it there issues once more.
    let replacement_a = exchange(&a, replacing(&shared)).await;
    assert!(
        replacement_a.is_token() && replacement_a != shared && replacement_a != *replacement_b,
        "replica A issues its own replacement"
    );
    assert_eq!(idp.posts(), 4, "one POST at replica A");

    // A consumer got replica A's newer token, which a downstream service now rejects; at
    // replica B the digest differs from B's own (older) live token: B answers with it.
    let older = exchange(&b, replacing(&replacement_a)).await;
    assert!(
        older == *replacement_b,
        "replica B answers with its own live token"
    );
    assert_eq!(idp.posts(), 4, "no POST");
    assert_eq!(
        (replica_a.rpcs(), replica_b.rpcs()),
        (2, 6),
        "every call reached its replica once"
    );
}

/// A `401` after the SDK lost its entry (`NoStore`: nothing stored; or the entry ended at
/// `max_ttl`): the conditional call reaches the resolver with the digest; the first one
/// replaces the plugin's token, a second pod's `401` on the same token then gets that
/// replacement without a POST.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_401_after_the_sdk_lost_its_entry_is_answered_by_the_plugin() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let replica = Replica::oidc(&idp).await;
    // Pod A stores nothing (max_ttl 0); pod B's entry ends after a minute.
    let (pod_a, _) = pod(&replica.directory, &json!({ "max_ttl": "0s" }));
    let (pod_b, time_b) = pod(&replica.directory, &json!({ "max_ttl": "60s" }));

    let token = exchange(&pod_a, request()).await;
    assert!(token.is_token());
    assert!(
        exchange(&pod_b, request()).await == token,
        "pod B gets the plugin's token"
    );
    assert_eq!((replica.rpcs(), idp.posts()), (2, 1));
    time_b.advance(Duration::from_secs(61));

    let replacement = exchange(&pod_a, replacing(&token)).await;
    assert!(
        replacement.is_token() && replacement != token,
        "pod A gets a replacement"
    );
    assert_eq!(idp.posts(), 2, "one POST replaces the plugin's token");

    let from_plugin = exchange(&pod_b, replacing(&token)).await;
    assert!(
        from_plugin == replacement,
        "pod B gets the plugin's replacement"
    );
    assert_eq!(idp.posts(), 2, "no POST");
    assert_eq!(
        replica.rpcs(),
        4,
        "both conditional calls reached the resolver"
    );
}

/// A definitive rejection during a background refresh retires the SDK entry: the barrier gets
/// the rejection, and the next call gets it from the backoff window without a resolver call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejection_during_a_refresh_retires_the_entry() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let replica = Replica::oidc(&idp).await;
    let (pod, time) = pod(
        &replica.directory,
        &json!({ "min_backoff": "30s", "max_backoff": "60s" }),
    );
    let first = exchange(&pod, request()).await;
    assert!(first.is_token());

    idp.revoke();
    idp.hold();
    time.advance(Duration::from_secs(230));
    assert!(
        ordinary(&pod).await == first,
        "the call that starts the refresh"
    );
    // The background POST arrives (and is held) before the barrier starts.
    idp.until_posts(2).await;
    let barrier = barrier(&pod, &first);
    idp.release();
    let refreshed = barrier.await.unwrap();
    assert!(
        refreshed == Answer::Rejected,
        "the background load is rejected"
    );
    assert_eq!(
        (replica.rpcs(), idp.posts()),
        (2, 2),
        "one background call and POST"
    );

    assert!(
        ordinary(&pod).await == Answer::Rejected,
        "the entry is retired"
    );
    assert_eq!(
        replica.rpcs(),
        2,
        "the rejection is repeated without a call"
    );
}

/// A plaintext 502 or 504 from a gateway in front of the resolver during a background refresh
/// is an outage, not a fault: the live entry keeps serving ordinary callers without another
/// resolver call during the backoff window, while a recovery caller sees the outage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gateway_failure_during_a_refresh_keeps_the_entry() {
    for status in [502, 504] {
        let idp = MockIdp::spawn(Duration::from_secs(300));
        let replica = Replica::oidc(&idp).await;
        let (pod, time) = pod(
            &replica.directory,
            &json!({ "min_backoff": "30s", "max_backoff": "60s" }),
        );
        let first = exchange(&pod, request()).await;
        assert!(first.is_token());

        replica.proxy.fail_with(Some(status));
        time.advance(Duration::from_secs(230));
        assert!(
            ordinary(&pod).await == first,
            "the call that starts the refresh"
        );
        replica.proxy.until_requests(EXCHANGE, 2).await;
        let recovery = barrier(&pod, &first).await.unwrap();
        assert!(
            recovery == Answer::Failed,
            "HTTP {status}: a recovery caller sees the outage, never the old token"
        );

        assert!(
            ordinary(&pod).await == first,
            "HTTP {status}: the live entry keeps serving"
        );
        assert_eq!(
            (
                replica.proxy.requests(EXCHANGE),
                replica.backend.exchanges(),
                idp.posts()
            ),
            (2, 1, 1),
            "HTTP {status}: no call during the backoff window; the refresh never reached the backend"
        );
    }
}

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(31), Uuid::from_u128(32), Vec::new())
}

/// The SDK over a backend without a cache: `MaxAge` results are reused by the SDK, `NoStore`
/// ones reach the resolver on every call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sdk_caches_over_a_backend_without_a_cache() {
    for (policy, expected) in [
        (CachePolicy::MaxAge(Duration::from_secs(60)), 1),
        (CachePolicy::NoStore, 5),
    ] {
        let mock = Arc::new(MockAuthNResolver::new());
        mock.exchange_returns(Ok(ClientCredentialsOutcome::Issued(
            ClientCredentialsResult::new(identity(), policy).with_access_token("cacheless"),
        )));
        let replica = Replica::over(mock).await;
        let pod = remote_fixture::resolving(&replica.directory, None);

        for _ in 0..5 {
            assert!(exchange(&pod, request()).await.is_token());
        }
        assert_eq!(replica.rpcs(), expected, "resolver calls for {policy:?}");
    }
}
