#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Count OIDC token POSTs to check shared issuance, digest-based replacement
//! and background refresh across independent SDK caches and a cold plugin cache.
//!
//! Advance [`CacheTime`] to trigger refresh. Real time only bounds waits.
//! Compare tokens by equality and set size to keep them out of failure messages.

mod remote_fixture;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::cache::CacheTime;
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
            result.access_token.expose_secret().to_owned(),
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
async fn fresh_without_a_previous_token_bypasses_both_sdk_and_plugin_caches() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let (_resolver, directory, counting) = served(&idp, 100).await;
    let api = remote_fixture::resolving(&directory, None);
    let other = remote_fixture::resolving(&directory, None);

    // The first client hits its SDK cache. The second hits the shared plugin cache.
    for client in [&api, &api, &other] {
        assert!(exchange(client, request()).await.is_some());
    }
    assert_eq!(counting.exchanges(), 2);
    assert_eq!(idp.posts(), 1);

    // Count issuance attempts because the provider may return identical bytes.
    assert!(exchange(&api, request().with_fresh(true)).await.is_some());
    assert_eq!(counting.exchanges(), 3, "the SDK forwarded the request");
    assert_eq!(idp.posts(), 2, "the plugin requested issuance");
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
    // The SDK cache runs on controlled time: its refresh point is reached by advancing it, and
    // real time only bounds the waits. A one-minute token with a one-second margin: the
    // refresh point falls between about 41s and 48s, the entry serves until about 59s.
    let time = CacheTime::new();
    let idp = MockIdp::spawn(Duration::from_secs(60));
    let (_resolver, directory, _counting) = served(&idp, 1).await;
    let cache = remote_fixture::resolving_at(&directory, &short_margin(), &time);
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

    // The refresh POST is held: past the refresh point one call starts the background load
    // and is served the old token; so is every call while the POST is held.
    idp.hold();
    time.advance(Duration::from_secs(50));
    assert_eq!(
        token(&bounded(exchange(&cache, request())).await),
        token(&first),
        "the call that starts the refresh"
    );
    idp.until_posts(3).await;
    assert_eq!(
        token(&bounded(exchange(&cache, request())).await),
        token(&first),
        "the old entry serves while the refresh is held"
    );
    let settled = barrier(&cache, &first);
    idp.release();
    let refreshed = bounded(settled).await.expect("the barrier completes");

    let (Some((new_token, new_expiry)), Some((old_token, old_expiry))) = (&refreshed, &first)
    else {
        panic!("both reads are issued tokens");
    };
    assert!(new_token != old_token, "a new token");
    // JWT `exp` has one-second resolution and the cache clock, not real time, reached the
    // refresh point: the new deadline is not earlier, and may fall in the same second.
    assert!(
        matches!((new_expiry, old_expiry), (Some(new), Some(old)) if new >= old),
        "not an earlier deadline"
    );
    assert_eq!(
        token(&exchange(&cache, request()).await),
        new_token.as_str(),
        "the refresh is stored"
    );
    assert_eq!(idp.posts(), 3);
}

/// `call`, bounded on the real clock so a lost signal fails the test instead of hanging it.
async fn bounded<F: std::future::Future>(call: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call completes")
}

/// Wait for refresh without another request. A conditional call joins
/// the load or reads the replacement if the load already finished.
fn barrier(cache: &Arc<dyn AuthNResolverApi>, old: &Issued) -> tokio::task::JoinHandle<Issued> {
    let cache = Arc::clone(cache);
    let request = request().replacing(&secrecy::SecretString::from(token(old).to_owned()));
    tokio::spawn(async move { exchange(&cache, request).await })
}

/// With a 2s SDK TTL, each pod refreshes at 1.4–1.6s on its own clock,
/// well before the 300s token expires. A triggers one POST per cycle and B reuses
/// the replacement by digest. See `remote_s2s.rs` for deterministic coverage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn independent_caches_share_one_post_per_refresh_cycle() {
    let idp = MockIdp::spawn(Duration::from_secs(300));
    let (_resolver, directory, counting) = served(&idp, 100).await;
    let options: AuthNClientOptions =
        serde_json::from_value(json!({ "cache": { "s2s": { "max_ttl": "2s" } } }))
            .expect("options");
    let (time_a, time_b) = (CacheTime::new(), CacheTime::new());
    let (a, b) = (
        remote_fixture::resolving_at(&directory, &options, &time_a),
        remote_fixture::resolving_at(&directory, &options, &time_b),
    );
    let past_the_refresh_point = Duration::from_millis(1_700);

    let mut current = exchange(&a, request()).await;
    assert!(current.is_some(), "cache A loads");
    assert_eq!(
        token(&exchange(&b, request()).await),
        token(&current),
        "cache B gets the plugin's token"
    );
    assert_eq!(idp.posts(), 1, "one POST for the first token");

    for cycle in 1..=2 {
        let posts = idp.posts();
        let previous = current.clone();

        idp.hold();
        time_a.advance(past_the_refresh_point);
        assert_eq!(
            token(&bounded(exchange(&a, request())).await),
            token(&previous),
            "cycle {cycle}: the call that starts cache A's refresh"
        );
        idp.until_posts(posts + 1).await;
        let settled = barrier(&a, &previous);
        idp.release();
        current = bounded(settled).await.expect("cache A's barrier completes");
        assert!(
            current.is_some() && token(&current) != token(&previous),
            "cycle {cycle}: cache A refreshed"
        );
        assert_eq!(
            idp.posts(),
            posts + 1,
            "cycle {cycle}: one POST for cache A's refresh"
        );

        let rpcs = counting.exchanges();
        time_b.advance(past_the_refresh_point);
        assert_eq!(
            token(&bounded(exchange(&b, request())).await),
            token(&previous),
            "cycle {cycle}: the call that starts cache B's refresh"
        );
        counting.until_exchanges(rpcs + 1).await;
        let caught_up = bounded(barrier(&b, &previous))
            .await
            .expect("cache B's barrier completes");
        assert_eq!(
            token(&caught_up),
            token(&current),
            "cycle {cycle}: cache B takes cache A's replacement"
        );
        assert_eq!(
            idp.posts(),
            posts + 1,
            "cycle {cycle}: cache B takes the replacement without a POST"
        );
    }
}
