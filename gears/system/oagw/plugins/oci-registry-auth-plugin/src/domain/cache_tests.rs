use super::*;
use url::Url;

fn key(tenant: u128, request: (&str, Option<&str>, Option<&str>, &str)) -> CacheKey {
    let (endpoint, service, scope, authorization) = request;
    CacheKey::new(
        Uuid::from_u128(tenant),
        &TokenRequest {
            endpoint: &Url::parse(endpoint).unwrap(),
            service,
            scope,
            authorization,
        },
    )
}

/// A token is shared only by requests that agree in every part.
#[test]
fn every_part_of_the_exchange_is_in_the_key() {
    let base = ("https://a/t", Some("s"), Some("x"), "Basic 1");
    let keys = [
        key(1, base),
        key(2, base),
        key(1, ("https://b/t", Some("s"), Some("x"), "Basic 1")),
        key(1, ("https://a/t", Some("sx"), Some(""), "Basic 1")),
        key(1, ("https://a/t", None, Some("x"), "Basic 1")),
        key(1, ("https://a/t", Some("s"), None, "Basic 1")),
        key(1, ("https://a/t", Some("s"), Some("y"), "Basic 1")),
        key(1, ("https://a/t", Some("s"), Some("x"), "Basic 2")),
    ];
    assert!(key(1, base) == keys[0]);
    for (i, a) in keys.iter().enumerate() {
        for (j, b) in keys.iter().enumerate() {
            assert_eq!(i == j, a == b, "{i} {j}");
        }
    }
}

#[test]
fn a_token_is_dropped_before_it_expires() {
    let secs = Duration::from_secs;
    for (lifetime, elapsed, ttl) in [
        (secs(300), secs(0), secs(270)),
        (secs(300), secs(10), secs(260)),
        (secs(60), secs(0), secs(30)),
        (secs(20), secs(0), secs(10)),
        (secs(20), secs(20), secs(0)),
        (secs(0), secs(0), secs(0)),
    ] {
        assert_eq!(usable_for(lifetime, elapsed), ttl);
    }
}

#[tokio::test(start_paused = true)]
async fn the_cache_is_bounded_in_size_and_time() {
    let cache = TokenCache::new(NonZeroUsize::new(2).unwrap(), Duration::from_mins(1));
    let keys: Vec<CacheKey> = (0..3)
        .map(|tenant| key(tenant, ("https://a/t", None, None, "")))
        .collect();
    let token = |t: &str| Zeroizing::new(t.to_owned());
    let get = |i: usize| cache.get(&keys[i]).map(|t| t.to_string());

    cache.put(keys[0], token("zero"), Duration::ZERO);
    assert_eq!(get(0), None);

    cache.put(keys[0], token("0"), Duration::from_hours(1));
    cache.put(keys[1], token("1"), Duration::from_secs(10));
    assert_eq!(get(0).as_deref(), Some("0"));
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(get(1), None);
    // The configured limit, not the token's hour.
    tokio::time::advance(Duration::from_secs(50)).await;
    assert_eq!(get(0), None);

    for (i, k) in keys.iter().enumerate() {
        cache.put(*k, token(&i.to_string()), Duration::from_secs(10));
    }
    assert_eq!(
        [get(0), get(1), get(2)].map(|t| t.is_some()),
        [false, true, true]
    );
}
