//! Unit tests for the service-layer rate limits.

use super::*;
use crate::throttling::{KeyConfig, RateSpec, RetryAfter, RouteThrottling};
use axum::http::Method;
use axum::response::IntoResponse;
use toolkit_security::RouteAuth;
use uuid::Uuid;

/// A zone whose tokens do not come back during a test: one per second, and
/// `burst` available at once.
fn zone(key_type: KeyType, burst: u32) -> RateLimitZone {
    RateLimitZone {
        rate_limit: RateSpec { rps: 1 },
        burst_limit: burst,
        response_status_code: 429,
        response_retry_after: RetryAfter::Auto,
        key: KeyConfig { key_type },
        max_keys: 100,
    }
}

fn settings(zone: RateLimitZone) -> ThrottlingSettings {
    let mut settings = ThrottlingSettings::default();
    settings.rate_limit_zones.insert("z".to_owned(), zone);
    settings
}

fn limits(zone: RateLimitZone) -> ServiceRateLimits {
    ServiceRateLimits::new(&settings(zone)).unwrap()
}

fn ctx(subject: u128, tenant: u128) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(subject))
        .subject_tenant_id(Uuid::from_u128(tenant))
        .build()
        .unwrap()
}

fn route(path: &str, zone: &str, dry_run: bool) -> ThrottledRoute {
    ThrottledRoute {
        method: Method::POST,
        path: path.to_owned(),
        auth: RouteAuth::Authenticated,
        throttling: Some(RouteThrottling {
            rate_limit_zone: Some(zone.to_owned()),
            in_flight_limit_zone: None,
            require_security_context: true,
            dry_run,
        }),
    }
}

fn claim_error(limits: &ServiceRateLimits, zone: &str) -> String {
    limits
        .limiter(zone)
        .expect_err("the claim must be refused")
        .to_string()
}

#[test]
fn a_tenant_budget_is_shared_by_its_subjects_and_isolated_from_others() {
    let limiter = limits(zone(KeyType::Tenant, 2)).limiter("z").unwrap();
    limiter.check(&ctx(1, 10)).unwrap();
    limiter.check(&ctx(2, 10)).unwrap();
    let refused = limiter.check(&ctx(3, 10)).unwrap_err();
    assert!(
        matches!(&refused, RateLimitRejection::LimitExceeded { zone, retry_after_seconds: 1 }
            if zone == "z"),
        "{refused:?}"
    );
    // A subject seen in the exhausted tenant has a fresh budget in another one.
    limiter.check(&ctx(1, 20)).unwrap();
    limiter.check(&ctx(1, 20)).unwrap();
    limiter.check(&ctx(1, 20)).unwrap_err();
}

#[test]
fn an_identity_budget_is_per_subject() {
    let limiter = limits(zone(KeyType::Identity, 1)).limiter("z").unwrap();
    limiter.check(&ctx(1, 10)).unwrap();
    limiter.check(&ctx(1, 10)).unwrap_err();
    limiter.check(&ctx(2, 10)).unwrap();
}

#[test]
fn an_instance_budget_spans_all_callers_of_one_process_only() {
    let settings = settings(zone(KeyType::Instance, 2));
    // Two registries stand for two replicas with the same configuration.
    let first = ServiceRateLimits::new(&settings).unwrap();
    let second = ServiceRateLimits::new(&settings).unwrap();

    let limiter = first.limiter("z").unwrap();
    limiter.check(&ctx(1, 10)).unwrap();
    limiter.check(&SecurityContext::anonymous()).unwrap();
    limiter.check(&ctx(2, 20)).unwrap_err();

    let replica = second.limiter("z").unwrap();
    replica.check(&ctx(1, 10)).unwrap();
    replica.check(&ctx(2, 20)).unwrap();
    replica.check(&ctx(2, 20)).unwrap_err();
}

#[test]
fn every_claim_of_a_zone_shares_one_budget() {
    let limits = limits(zone(KeyType::Tenant, 2));
    let a = limits.limiter("z").unwrap();
    let b = limits.limiter("z").unwrap();
    a.check(&ctx(1, 10)).unwrap();
    b.check(&ctx(1, 10)).unwrap();
    a.check(&ctx(1, 10)).unwrap_err();
}

#[test]
fn a_missing_identity_is_refused_and_spends_nothing() {
    for key_type in [KeyType::Tenant, KeyType::Identity] {
        let mut cfg = zone(key_type, 1);
        cfg.max_keys = 1;
        let limiter = limits(cfg).limiter("z").unwrap();
        for anonymous in [SecurityContext::anonymous(), ctx(1, 0), ctx(0, 10)] {
            assert_eq!(
                limiter.check(&anonymous).unwrap_err(),
                RateLimitRejection::MissingIdentity {
                    zone: "z".to_owned()
                }
            );
        }
        // Neither the only key slot nor its token was taken.
        limiter.check(&ctx(1, 10)).unwrap();
    }
}

#[test]
fn a_zone_the_service_layer_cannot_enforce_is_refused() {
    let err = claim_error(&limits(zone(KeyType::Tenant, 1)), "missing");
    assert!(err.contains("undefined rate_limit zone 'missing'"), "{err}");

    let err = claim_error(&limits(zone(KeyType::Ip, 1)), "z");
    assert!(err.contains("ip-keyed"), "{err}");

    let mut cfg = zone(KeyType::Tenant, 1);
    cfg.response_status_code = 503;
    let err = claim_error(&limits(cfg), "z");
    assert!(err.contains("response_status_code 503"), "{err}");

    let mut invalid = zone(KeyType::Tenant, 1);
    invalid.max_keys = 0;
    let err = ServiceRateLimits::new(&settings(invalid))
        .expect_err("an invalid zone must be refused")
        .to_string();
    assert!(err.contains("max_keys must be greater than 0"), "{err}");
}

#[test]
fn auth_disabled_refuses_caller_keys_but_not_the_instance_key() {
    for key_type in [KeyType::Tenant, KeyType::Identity] {
        let mut cfg = settings(zone(key_type, 1));
        cfg.auth_disabled = true;
        let err = claim_error(&ServiceRateLimits::new(&cfg).unwrap(), "z");
        assert!(err.contains("auth_disabled=true"), "{err}");
    }
    let mut cfg = settings(zone(KeyType::Instance, 1));
    cfg.auth_disabled = true;
    assert!(ServiceRateLimits::new(&cfg).unwrap().limiter("z").is_ok());
}

#[test]
fn an_http_binding_of_a_service_zone_is_refused() {
    let mut cfg = settings(zone(KeyType::Tenant, 1));
    cfg.rate_limit_zones
        .insert("http".to_owned(), zone(KeyType::Tenant, 1));
    let limits = ServiceRateLimits::new(&cfg).unwrap();
    limits.limiter("z").unwrap();

    for dry_run in [false, true] {
        let err = limits
            .reserve_http(&[route("/a", "http", false), route("/b", "z", dry_run)])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("POST /b") && err.contains("zone 'z'") && err.contains("counted twice"),
            "{err}"
        );
    }
    // The refused call reserved nothing.
    assert!(limits.limiter("http").is_ok());
}

#[test]
fn a_service_claim_of_an_http_zone_is_refused() {
    let limits = limits(zone(KeyType::Tenant, 1));
    let routes = [route("/a", "z", false), route("/b", "z", false)];
    limits.reserve_http(&routes).unwrap();
    // A router rebuild repeats the reservation.
    limits.reserve_http(&routes).unwrap();
    let err = claim_error(&limits, "z");
    assert!(
        err.contains("POST /a") && err.contains("counted twice"),
        "{err}"
    );
}

#[test]
fn max_keys_refuses_new_keys_while_tracked_ones_keep_their_budget() {
    let mut cfg = zone(KeyType::Tenant, 5);
    cfg.max_keys = 2;
    // Sweeps are allowed on every call and must not evict busy keys.
    let limits = limits(cfg).with_sweep_interval(Duration::ZERO);
    let limiter = limits.limiter("z").unwrap();
    limiter.check(&ctx(1, 10)).unwrap();
    limiter.check(&ctx(1, 20)).unwrap();
    for tenant in 30..60 {
        assert_eq!(
            limiter.check(&ctx(1, tenant)).unwrap_err(),
            RateLimitRejection::KeyCapacity {
                zone: "z".to_owned(),
                retry_after_seconds: KEY_PRUNE_INTERVAL.as_secs(),
            }
        );
    }
    assert_eq!(limiter.state.zone.limiter.len(), 2);
    limiter.check(&ctx(1, 10)).unwrap();
}

#[test]
fn replenished_keys_make_room_for_new_ones() {
    let mut cfg = zone(KeyType::Tenant, 1);
    cfg.rate_limit.rps = 1000;
    cfg.max_keys = 1;
    let limits = limits(cfg).with_sweep_interval(Duration::ZERO);
    let limiter = limits.limiter("z").unwrap();
    limiter.check(&ctx(1, 10)).unwrap();
    // The bucket of tenant 10 replenishes within 2 ms.
    std::thread::sleep(Duration::from_millis(20));
    limiter.check(&ctx(1, 20)).unwrap();
    assert_eq!(limiter.state.zone.limiter.len(), 1);
}

#[test]
fn a_full_zone_is_swept_once_per_interval() {
    let mut cfg = zone(KeyType::Tenant, 1);
    cfg.rate_limit.rps = 1000;
    cfg.max_keys = 1;
    // Default interval: the first sweep is allowed, the next one is 10 s away.
    let limiter = limits(cfg).limiter("z").unwrap();
    limiter.check(&ctx(1, 10)).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    limiter.check(&ctx(1, 20)).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert!(matches!(
        limiter.check(&ctx(1, 30)).unwrap_err(),
        RateLimitRejection::KeyCapacity { .. }
    ));
}

#[test]
fn concurrent_callers_of_a_full_zone_share_one_sweep() {
    const THREADS: usize = 8;
    let mut cfg = zone(KeyType::Tenant, 1);
    cfg.max_keys = 1;
    let limiter = limits(cfg).limiter("z").unwrap();
    let start = std::sync::Barrier::new(THREADS);
    let sweeps = std::thread::scope(|s| {
        let callers: Vec<_> = (0..THREADS)
            .map(|_| {
                s.spawn(|| {
                    start.wait();
                    limiter.state.sweep()
                })
            })
            .collect();
        callers
            .into_iter()
            .map(|caller| caller.join().unwrap())
            .filter(|swept| *swept)
            .count()
    });
    assert_eq!(sweeps, 1);
}

/// With no interval, every refused call may sweep while others admit. At the
/// last reset fewer than `CAP` buckets are busy; each thread can add one key it
/// was admitted for before the reset and overshoot the new set by one more.
#[test]
fn the_key_bound_holds_under_concurrency() {
    const THREADS: u64 = 8;
    const TENANTS: u128 = 200;
    const CAP: u64 = 16;
    let mut cfg = zone(KeyType::Tenant, 5);
    cfg.max_keys = CAP;
    let limiter = limits(cfg)
        .with_sweep_interval(Duration::ZERO)
        .limiter("z")
        .unwrap();
    std::thread::scope(|s| {
        for t in 1..=THREADS {
            let limiter = &limiter;
            s.spawn(move || {
                for k in 1..=TENANTS {
                    let _outcome = limiter.check(&ctx(1, u128::from(t) * 1000 + k));
                }
            });
        }
    });
    let tracked = limiter.state.zone.limiter.len() as u64;
    let bound = 2 * (CAP + THREADS);
    assert!(tracked <= bound, "{tracked} keys tracked, bound {bound}");
}

#[test]
fn debug_names_the_zone_and_its_key() {
    let limits = limits(zone(KeyType::Tenant, 1));
    assert!(format!("{limits:?}").contains("\"z\""));
    let limiter = format!("{:?}", limits.limiter("z").unwrap());
    assert!(
        limiter.contains("\"z\"") && limiter.contains("Tenant"),
        "{limiter}"
    );
}

#[test]
fn a_fixed_retry_after_is_reported() {
    let mut cfg = zone(KeyType::Instance, 1);
    cfg.response_retry_after = RetryAfter::Seconds(7);
    let limiter = limits(cfg).limiter("z").unwrap();
    limiter.check(&SecurityContext::anonymous()).unwrap();
    assert_eq!(
        limiter.check(&SecurityContext::anonymous()).unwrap_err(),
        RateLimitRejection::LimitExceeded {
            zone: "z".to_owned(),
            retry_after_seconds: 7,
        }
    );
}

#[tokio::test]
async fn rejections_render_as_canonical_problems() {
    let zone = || "z".to_owned();
    let cases = [
        (
            RateLimitRejection::LimitExceeded {
                zone: zone(),
                retry_after_seconds: 7,
            },
            429,
            Some("7"),
            ("/violations/0/description", "rate_limit limit exceeded"),
        ),
        (
            RateLimitRejection::KeyCapacity {
                zone: zone(),
                retry_after_seconds: 10,
            },
            429,
            Some("10"),
            ("/violations/0/description", "max_keys limit exceeded"),
        ),
        (
            RateLimitRejection::MissingIdentity { zone: zone() },
            401,
            None,
            ("/reason", "IDENTITY_REQUIRED"),
        ),
    ];
    for (rejection, status, retry_after, (pointer, expected)) in cases {
        let response = CanonicalError::from(rejection).into_response();
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(
            response
                .headers()
                .get("retry-after")
                .map(|v| v.to_str().unwrap()),
            retry_after
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            problem["context"].pointer(pointer),
            Some(&serde_json::json!(expected)),
            "{problem}"
        );
    }
}
