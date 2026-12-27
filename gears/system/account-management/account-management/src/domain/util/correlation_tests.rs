use toolkit::api::with_request_id;

use super::correlation_id;

async fn kept(id: &str) -> Option<String> {
    with_request_id(Some(id.to_owned()), async { correlation_id() }).await
}

#[tokio::test]
async fn an_id_of_up_to_128_visible_ascii_characters_is_kept() {
    for id in ["r", "req-42", "!~", &"r".repeat(128)] {
        assert_eq!(kept(id).await.as_deref(), Some(id));
    }
}

#[tokio::test]
async fn any_other_id_counts_as_none() {
    for id in [
        "",
        "req 42",
        "req\t42",
        "req\n42",
        "req\u{7f}",
        "schl\u{fc}ssel",
        &"r".repeat(129),
        &"r".repeat(60_000),
    ] {
        assert_eq!(kept(id).await, None, "{} characters", id.len());
    }
}

#[tokio::test]
async fn work_without_a_request_has_none() {
    assert_eq!(correlation_id(), None);
}
