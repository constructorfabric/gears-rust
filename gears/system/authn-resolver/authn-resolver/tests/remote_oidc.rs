#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! S2S through the remote fixture with the OIDC backend against a counting token endpoint
//! (Task 3 step 9): coalescing at the SDK cache and at the plugin's shared cache, compare and
//! refresh across independent SDK caches, a background refresh over a cold plugin entry, and
//! refresh cycles shared by independent caches.
//!
//! Tokens are compared through booleans and set sizes only, so a failure never prints one.
//! Refresh tests run on the real clock (a real `IdP` and listener), with tokens valid for a
//! few seconds.

mod remote_fixture;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::{
    AuthNClientOptions, AuthNResolverApi, AuthNResolverPluginBackend, ClientCredentialsOutcome,
    ClientCredentialsRequest,
};
use remote_fixture::idp::{CLIENT_ID, CLIENT_SECRET, MockIdp};
use remote_fixture::{Backend, Counting, Directory, Resolver};
use serde_json::json;
use time::UtcDateTime;

/// An issued token and its expiry, or `None` for anything else.
type Issued = Option<(String, Option<UtcDateTime>)>;

async fn exchange(api: &Arc<dyn AuthNResolverApi>, request: ClientCredentialsRequest) -> Issued {
    match api
        .exchange_client_credentials(remote_fixture::marker(), request)
        .await
    {
        Ok(ClientCredentialsOutcome::Issued(result)) => Some((
            result.access_token.as_ref()?.expose_secret().to_owned(),
            result.security_context.expires_at,
        )),
        _ => None,
    }
}

fn request() -> ClientCredentialsRequest {
    ClientCredentialsRequest::new(CLIENT_ID, CLIENT_SECRET)
}

fn token(issued: &Issued) -> &str {
    issued.as_ref().map_or("", |(token, _)| token.as_str())
}

/// A dedicated resolver over the OIDC backend on `idp`, registered in a fresh directory, and
/// the backend's call counter (one call per request the resolver served).
async fn served(idp: &MockIdp, max_entries: usize) -> (Resolver, Arc<Directory>, Arc<Counting>) {
    let plugin = idp.plugin_with(Duration::from_secs(300), max_entries);
    let counting = Counting::new(plugin);
    let directory = Arc::new(Directory::default());
    let backend = Arc::clone(&counting) as Arc<dyn AuthNResolverPluginBackend>;
    let resolver = remote_fixture::dedicated(Backend::Double(backend), &directory).await;
    (resolver, directory, counting)
}

/// S2S options whose margin suits tokens valid for a few seconds.
fn short_margin() -> AuthNClientOptions {
    serde_json::from_value(json!({ "cache": { "s2s": { "safety_margin": "1s" } } }))
        .expect("options")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_s2s_calls_are_one_post_at_the_token_endpoint() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let (_resolver, directory, counting) = served(&idp, 100).await;

    // One consumer: its SDK cache coalesces, one call reaches the resolver.
    let consumer = remote_fixture::consumer(&directory).await;
    let calls: Vec<_> = (0..8)
        .map(|_| {
            let api = Arc::clone(&consumer.api);
            tokio::spawn(async move { exchange(&api, request()).await })
        })
        .collect();
    let mut tokens = HashSet::new();
    for call in calls {
        tokens.insert(token(&call.await.unwrap()).to_owned());
    }
    assert_eq!(counting.exchanges(), 1, "one call reached the resolver");
    assert_eq!(idp.posts(), 1, "one POST");

    // Independent SDK caches: each reaches the resolver, the plugin's cache answers.
    let clients: Vec<_> = (0..8)
        .map(|_| remote_fixture::resolving(&directory, None))
        .collect();
    let calls: Vec<_> = clients
        .iter()
        .map(|api| {
            let api = Arc::clone(api);
            tokio::spawn(async move { exchange(&api, request()).await })
        })
        .collect();
    for call in calls {
        tokens.insert(token(&call.await.unwrap()).to_owned());
    }
    assert_eq!(counting.exchanges(), 9);
    assert_eq!(idp.posts(), 1, "still one POST");
    assert!(!tokens.contains(""), "every call was issued a token");
    assert_eq!(tokens.len(), 1, "one token for everyone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_rejections_across_caches_is_one_post_and_one_new_token() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let (resolver, directory, _counting) = served(&idp, 100).await;
    let caches: Vec<_> = (0..2)
        .map(|_| remote_fixture::resolving(&directory, None))
        .collect();
    let a = exchange(&caches[0], request()).await;
    assert!(a.is_some());
    assert!(
        token(&exchange(&caches[1], request()).await) == token(&a),
        "the plugin's A"
    );
    assert_eq!(idp.posts(), 1);

    // Every caller saw A rejected downstream (401s) and asks for a replacement.
    let burst: Vec<_> = (0..6)
        .map(|n| {
            let api = Arc::clone(&caches[n % 2]);
            let rejected = secrecy::SecretString::from(token(&a).to_owned());
            tokio::spawn(async move { exchange(&api, request().replacing(&rejected)).await })
        })
        .collect();
    let mut replacements = HashSet::new();
    for call in burst {
        replacements.insert(token(&call.await.unwrap()).to_owned());
    }

    assert_eq!(idp.posts(), 2, "one POST for the burst");
    assert_eq!(replacements.len(), 1, "one distinct token B");
    assert!(!replacements.contains("") && !replacements.contains(token(&a)));

    // A forced and conditional call while the plugin holds a distinct live token: that token.
    let fixed = remote_fixture::fixed(&resolver.base_url);
    let held = exchange(
        &fixed,
        request()
            .with_fresh(true)
            .replacing(&secrecy::SecretString::from(token(&a).to_owned())),
    )
    .await;
    assert!(replacements.contains(token(&held)), "the plugin's B");
    assert_eq!(idp.posts(), 2, "no POST");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_refresh_over_a_cold_plugin_entry_issues_a_new_token() {
    let idp = MockIdp::spawn(Duration::from_secs(4));
    let (_resolver, directory, _counting) = served(&idp, 1).await;
    let cache = remote_fixture::resolving(&directory, Some(&short_margin()));
    let first = exchange(&cache, request()).await;
    assert!(first.is_some());
    // Another client takes the plugin's only slot: the first client's entry is cold.
    let other = remote_fixture::resolving(&directory, None);
    assert!(
        exchange(
            &other,
            ClientCredentialsRequest::new("svc-other", CLIENT_SECRET)
        )
        .await
        .is_some()
    );
    assert_eq!(idp.posts(), 2);

    // Until the refresh POSTs, every call is served the old token: a call that missed instead
    // would have POSTed and returned a new one itself.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while idp.posts() < 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the background refresh POSTs"
        );
        let served_old = exchange(&cache, request()).await;
        assert!(
            served_old.is_some() && token(&served_old) == token(&first),
            "the old entry serves meanwhile"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut refreshed = exchange(&cache, request()).await;
    while refreshed.is_some() && token(&refreshed) == token(&first) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the refresh is stored"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        refreshed = exchange(&cache, request()).await;
    }

    let (Some((new_token, new_expiry)), Some((old_token, old_expiry))) = (&refreshed, &first)
    else {
        panic!("both reads are issued tokens");
    };
    assert!(new_token != old_token, "a new token");
    assert!(
        matches!((new_expiry, old_expiry), (Some(new), Some(old)) if new > old),
        "a later deadline"
    );
    assert_eq!(idp.posts(), 3);
}

/// Call `cache` alone until `done` holds for the token it serves (real clock, bounded). A
/// failure names the hop counts: resolver calls and token-endpoint POSTs.
async fn drive(
    cache: &Arc<dyn AuthNResolverApi>,
    hops: &(&Counting, &MockIdp),
    mut done: impl FnMut(&str) -> bool,
    what: &str,
) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let answer = exchange(cache, request()).await;
        let token = token(&answer);
        let (rpcs, posts) = (hops.0.exchanges(), hops.1.posts());
        assert!(
            !token.is_empty(),
            "{what}: every call is issued ({rpcs} RPCs, {posts} POSTs)"
        );
        if done(token) {
            return token.to_owned();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what}: timed out ({rpcs} RPCs, {posts} POSTs)"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wiring coverage on the real clock (the deterministic acceptance is `remote_s2s.rs`): two
/// independent SDK caches refreshing through one resolver replica share each replacement.
/// Tokens live 300s; the SDK reuses them for 2s (`max_ttl`), so its background refresh runs
/// about every 1.5s, away from the short-token degraded mode and second-level `exp`
/// boundaries. Per cycle, cache A alone is called until it serves a new token (its refresh
/// by digest: one POST), then cache B alone until it serves that token (taken from the
/// plugin: no POST). Driving one cache at a time keeps the target from moving while the other
/// catches up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn independent_caches_share_one_post_per_refresh_cycle() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let (_resolver, directory, counting) = served(&idp, 100).await;
    let options: AuthNClientOptions =
        serde_json::from_value(json!({ "cache": { "s2s": { "max_ttl": "2s" } } }))
            .expect("options");
    let (a, b) = (
        remote_fixture::resolving(&directory, Some(&options)),
        remote_fixture::resolving(&directory, Some(&options)),
    );
    let hops = (counting.as_ref(), &idp);

    let mut current = drive(&a, &hops, |_| true, "cache A loads").await;
    drive(
        &b,
        &hops,
        |token| token == current,
        "cache B gets the plugin's token",
    )
    .await;
    assert_eq!(idp.posts(), 1, "one POST for the first token");

    for cycle in 1..=2 {
        let before = idp.posts();
        let previous = current.clone();
        current = drive(&a, &hops, |token| token != previous, "cache A refreshes").await;
        assert_eq!(
            idp.posts(),
            before + 1,
            "cycle {cycle}: one POST for cache A's refresh"
        );
        drive(&b, &hops, |token| token == current, "cache B catches up").await;
        assert_eq!(
            idp.posts(),
            before + 1,
            "cycle {cycle}: cache B takes the replacement without a POST"
        );
    }
}
