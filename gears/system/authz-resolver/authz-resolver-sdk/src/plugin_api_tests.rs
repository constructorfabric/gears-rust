use std::num::NonZeroUsize;

use super::*;

#[test]
fn the_default_bounds_are_valid() {
    let cfg = BatchConcurrencyConfig::default();
    assert_eq!((cfg.max_concurrency, cfg.max_in_flight), (8, 64));
    cfg.validate().unwrap();
    let limits = BatchConcurrency::default();
    assert_eq!(limits.max_concurrency().get(), 8);
    assert_eq!(limits.in_flight().available_permits(), 64);
}

#[test]
fn the_config_section_parses_and_rejects_unknown_keys() {
    let cfg: BatchConcurrencyConfig =
        serde_json::from_value(serde_json::json!({ "max_concurrency": 2, "max_in_flight": 4 }))
            .unwrap();
    assert_eq!((cfg.max_concurrency, cfg.max_in_flight), (2, 4));
    let partial: BatchConcurrencyConfig =
        serde_json::from_value(serde_json::json!({ "max_concurrency": 2 })).unwrap();
    assert_eq!(partial.max_in_flight, 64);
    let err = serde_json::from_value::<BatchConcurrencyConfig>(
        serde_json::json!({ "max_concurency": 2 }),
    )
    .unwrap_err();
    assert!(err.to_string().contains("max_concurency"), "{err}");
}

type Case = ((usize, usize), &'static str);

#[test]
fn out_of_range_bounds_are_rejected_naming_the_key() {
    let cases: [Case; 4] = [
        ((0, 64), "max_concurrency"),
        (
            (MAX_BATCH_CONCURRENCY + 1, MAX_BATCH_IN_FLIGHT),
            "max_concurrency",
        ),
        ((8, 7), "max_in_flight"),
        ((8, MAX_BATCH_IN_FLIGHT + 1), "max_in_flight"),
    ];
    for ((max_concurrency, max_in_flight), key) in cases {
        let cfg = BatchConcurrencyConfig {
            max_concurrency,
            max_in_flight,
        };
        let err = BatchConcurrency::from_config(&cfg).unwrap_err();
        assert_eq!(err.key, key, "{err}");
        assert!(err.to_string().contains(&format!("batch.{key}")), "{err}");
    }
}

#[test]
fn inclusive_edges_are_accepted() {
    for (max_concurrency, max_in_flight) in [
        (1, 1),
        (MAX_BATCH_CONCURRENCY, MAX_BATCH_CONCURRENCY),
        (8, MAX_BATCH_IN_FLIGHT),
    ] {
        let limits = BatchConcurrency::from_config(&BatchConcurrencyConfig {
            max_concurrency,
            max_in_flight,
        })
        .unwrap();
        assert_eq!(
            limits.max_concurrency(),
            NonZeroUsize::new(max_concurrency).unwrap()
        );
        assert_eq!(limits.in_flight().available_permits(), max_in_flight);
    }
}

fn one_item_batch() -> EvaluationBatchRequest {
    serde_json::from_value(serde_json::json!({
        "subject": { "id": "00000000-0000-0000-0000-000000000001" },
        "action": { "name": "read" },
        "resource": { "type": "gts.cf.core.users.user.v1~" },
        "context": {},
        "evaluations": [{}]
    }))
    .unwrap()
}

#[tokio::test]
async fn a_closed_semaphore_fails_the_batch_as_internal() {
    let limits = BatchConcurrency::default();
    limits.in_flight().close();
    let err = evaluate_batch_concurrently(&one_item_batch(), &limits, |_| async {
        unreachable!("no item runs without a permit")
    })
    .await
    .unwrap_err();
    assert!(
        matches!(&err, AuthZResolverError::Internal(msg) if msg.contains("semaphore closed")),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_item_error_keeps_its_variant() {
    let err =
        evaluate_batch_concurrently(&one_item_batch(), &BatchConcurrency::default(), |_| async {
            Err(AuthZResolverError::NoPluginAvailable)
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, AuthZResolverError::NoPluginAvailable),
        "{err:?}"
    );
}
