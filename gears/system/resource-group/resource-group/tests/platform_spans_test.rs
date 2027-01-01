#![allow(clippy::expect_used, clippy::doc_markdown)]
//! The spans of the platform reads, checked through the generated routes, which
//! have no handler of their own to carry one.
//!
//! Keep this the only test of its file. `set_default` installs the subscriber
//! for one thread, but `tracing` caches for the whole process whether a span is
//! enabled. Another test that opens the same span first, on a thread without
//! the subscriber, can turn it off here.

mod common;

use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::Request;
use toolkit::api::OpenApiRegistryImpl;
use toolkit_security::PlatformSecurityContext;
use tower::ServiceExt as _;
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use uuid::Uuid;

/// Name and `group.id` of a span.
type Span = (&'static str, Option<String>);

/// The `platform_*` spans that were opened.
#[derive(Clone, Default)]
struct PlatformSpans(Arc<Mutex<Vec<Span>>>);

impl<S: tracing::Subscriber> Layer<S> for PlatformSpans {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _id: &tracing::Id,
        _context: Context<'_, S>,
    ) {
        struct GroupId(Option<String>);
        impl Visit for GroupId {
            fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
                if field.name() == "group.id" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }

        let name = attributes.metadata().name();
        if name.starts_with("platform_") {
            let mut group = GroupId(None);
            attributes.record(&mut group);
            self.0.lock().expect("spans").push((name, group.0));
        }
    }
}

/// Every platform route opens the span it had with a hand-written handler, and
/// the span names the group.
#[tokio::test]
async fn platform_routes_open_their_spans() {
    let db = common::test_db().await;
    let app = common::register_routes(
        axum::Router::new(),
        &OpenApiRegistryImpl::new(),
        Arc::new(common::make_group_service(db.clone())),
        Arc::new(common::make_membership_service(db)),
    );
    let spans = PlatformSpans::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(spans.clone()));

    let id = Uuid::now_v7().to_string();
    for (path, name, group) in [
        ("/groups".to_owned(), "platform_list_groups", None),
        (format!("/groups/{id}"), "platform_get_group", Some(&id)),
        (
            format!("/groups/{id}/descendants"),
            "platform_get_group_descendants",
            Some(&id),
        ),
        (
            format!("/groups/{id}/ancestors"),
            "platform_get_group_ancestors",
            Some(&id),
        ),
        ("/memberships".to_owned(), "platform_list_memberships", None),
    ] {
        let request = Request::builder()
            .uri(format!("/resource-group/v1/platform{path}"))
            .extension(PlatformSecurityContext::outbound_marker())
            .body(Body::empty())
            .expect("a request");
        app.clone().oneshot(request).await.expect("a response");
        let opened = std::mem::take(&mut *spans.0.lock().expect("spans"));
        assert_eq!(opened, [(name, group.cloned())], "{path}");
    }
}
