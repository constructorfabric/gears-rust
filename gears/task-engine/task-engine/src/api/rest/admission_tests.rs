use http::Method;

use super::{Admission, Class};
use crate::config::AdmissionConfig;
use crate::domain::error::DomainError;

fn small() -> Admission {
    Admission::new(&AdmissionConfig {
        max_inflight_requests: 2,
        execution_reserved_permits: 1,
        acquire_timeout_ms: 20,
        retry_after_secs: 3,
        max_inflight_per_subject: 0,
    })
}

#[tokio::test]
async fn one_subject_cannot_take_every_permit_from_the_others() {
    let admission = Admission::new(&AdmissionConfig {
        max_inflight_requests: 4,
        execution_reserved_permits: 1,
        acquire_timeout_ms: 20,
        retry_after_secs: 3,
        max_inflight_per_subject: 2,
    });
    let (greedy, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let share = |class, subject| admission.share(class, subject);

    let first = share(Class::Shared, greedy).expect("a place");
    let _second = share(Class::Shared, greedy).expect("a place");
    // The subject holds its whole share: its next request is refused with
    // a hint, while half of the permits of the node are still free.
    match share(Class::Shared, greedy) {
        Err(DomainError::Overloaded { retry_after_secs }) => assert_eq!(retry_after_secs, 3),
        other => panic!("expected a refusal, got {other:?}"),
    }
    // Its heartbeats and completions are not refused: the execution path
    // takes no place, however many requests the subject has in work.
    for _ in 0..5 {
        let place = share(Class::Execution, greedy).expect("never refused");
        assert!(place.is_none());
    }
    // Another subject is not touched, and a claim needs no place here.
    assert!(share(Class::Shared, other).expect("a place").is_some());
    assert!(
        share(Class::Exempt, greedy)
            .expect("no place needed")
            .is_none()
    );
    // A request that ended gives its place back.
    drop(first);
    assert!(share(Class::Shared, greedy).expect("a place").is_some());
}

#[test]
fn the_class_of_a_request_follows_its_route() {
    let base = "/task-engine/v1";
    let class = |method: Method, path: &str| Class::of(&method, &format!("{base}{path}"));
    assert_eq!(class(Method::POST, "/tasks"), Class::Shared);
    assert_eq!(class(Method::GET, "/tasks"), Class::Shared);
    assert_eq!(class(Method::GET, "/tasks/1/entries"), Class::Shared);
    assert_eq!(class(Method::POST, "/tasks/1/retry"), Class::Shared);
    assert_eq!(
        class(Method::POST, "/admin/queues/q/release"),
        Class::Shared
    );
    assert_eq!(class(Method::POST, "/tasks/claim"), Class::Exempt);
    for route in [
        "/tasks/heartbeat",
        "/tasks/1/start",
        "/tasks/1/progress",
        "/tasks/1/entries",
        "/tasks/1/complete",
        "/tasks/1/fail",
        "/tasks/1/release",
        "/tasks/1/cancel",
        "/tasks/1/wait-conditions",
    ] {
        assert_eq!(class(Method::POST, route), Class::Execution, "{route}");
    }
}

#[tokio::test]
async fn a_full_node_refuses_new_work_but_still_takes_the_execution_path() {
    let admission = small();
    let first = admission.enter(Class::Shared).await.expect("a permit");
    let second = admission.enter(Class::Shared).await.expect("a permit");

    // The shared permits are gone: a create is refused, with a hint.
    let refused = admission.enter(Class::Shared).await.expect_err("full");
    assert!(matches!(
        refused,
        DomainError::Overloaded {
            retry_after_secs: 3
        }
    ));
    // A heartbeat still gets in, on the reserved permit.
    let heartbeat = admission.enter(Class::Execution).await.expect("reserved");
    assert!(heartbeat.is_some());
    // With the reserve used too, the execution path waits like the rest.
    admission
        .enter(Class::Execution)
        .await
        .expect_err("the reserve is used");
    // A claim takes no permit at all.
    assert!(
        admission
            .enter(Class::Exempt)
            .await
            .expect("free")
            .is_none()
    );

    // A finished request frees its permit for the next one.
    drop(first);
    admission
        .enter(Class::Shared)
        .await
        .expect("a freed permit");
    drop(second);
}

#[tokio::test]
async fn a_refused_request_gets_429_with_a_retry_hint() {
    use std::sync::Arc;

    use axum::Router;
    use axum::body::Body;
    use axum::routing::post;
    use http::{Request, StatusCode};
    use tower::ServiceExt;

    let admission = Arc::new(small());
    let layer = Arc::clone(&admission);
    let router = Router::new()
        .route("/task-engine/v1/tasks", post(|| async { "created" }))
        .layer(axum::middleware::from_fn(move |request, next| {
            super::admit(Arc::clone(&layer), request, next)
        }));
    let request = || {
        Request::builder()
            .method("POST")
            .uri("/task-engine/v1/tasks")
            .body(Body::empty())
            .expect("a request")
    };

    let passed = router.clone().oneshot(request()).await.expect("an answer");
    assert_eq!(passed.status(), StatusCode::OK);

    let held = [
        admission.enter(Class::Shared).await.expect("a permit"),
        admission.enter(Class::Shared).await.expect("a permit"),
    ];
    let refused = router.clone().oneshot(request()).await.expect("an answer");
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        refused
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("3")
    );
    drop(held);
    let passed = router.oneshot(request()).await.expect("an answer");
    assert_eq!(passed.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_body_is_read_up_to_the_limit_and_no_further() {
    use axum::body::Body;
    use http::Request;

    let admission = small().with_body_sizes(16, 8);
    let post = |body: Body| {
        Request::builder()
            .method("POST")
            .uri("/task-engine/v1/tasks")
            .body(body)
            .expect("a request")
    };

    // Under the limit: the handler gets the same bytes.
    let passed = admission
        .read_body(post(Body::from("0123456789")))
        .await
        .expect("read");
    let bytes = axum::body::to_bytes(passed.into_body(), 64)
        .await
        .expect("the body");
    assert_eq!(&bytes[..], b"0123456789");

    // A length that is declared above the limit is refused unread: the
    // body here never arrives, and the answer does not wait for it.
    let never = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
    let mut declared = post(Body::from_stream(never));
    declared
        .headers_mut()
        .insert(http::header::CONTENT_LENGTH, "17".parse().expect("a value"));
    let refused = admission.read_body(declared).await.expect_err("too large");
    assert!(matches!(refused, DomainError::BodyTooLarge { limit: 16 }));

    // A body that declares nothing is cut at the limit.
    let chunks =
        futures_util::stream::iter((0..4).map(|_| Ok::<_, std::io::Error>(b"01234567".to_vec())));
    let refused = admission
        .read_body(post(Body::from_stream(chunks)))
        .await
        .expect_err("too large");
    assert!(matches!(refused, DomainError::BodyTooLarge { limit: 16 }));
}
