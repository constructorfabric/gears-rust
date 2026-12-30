//! `DomainError -> CanonicalError`: the single authoritative mapping.
//!
//! The adapter only renders — REST and `ClientHub` share this `From` impl, so
//! they cannot classify one failure differently. Category names are exactly
//! those `#[resource_error]` generates; there is no `internal` category, so
//! unexpected failures map to `unknown`. The stable reason travels in the
//! machine-readable slot each category provides (`with_reason`,
//! `with_precondition_violation`, `with_field_violation`), never in the
//! human-readable detail — clients never parse detail strings.

use toolkit_canonical_errors::{CanonicalError, resource_error};

use crate::domain::diagnostics::logged;
use crate::domain::error::{DomainError, reasons};

/// Errors attributable to a graph node as a resource.
///
/// Every answer this module builds uses it, including the ones raised by the
/// type surface. A `GraphTypeError` was declared beside it and never used,
/// which promised a distinction the conversion cannot make: `DomainError`
/// does not carry which resource it is about, and one `From` impl serves every
/// operation. Making the distinction real means threading the subject through
/// the domain error, which is a deliberate change rather than a drive-by one;
/// the unused declaration is gone so it does not read as already made.
#[resource_error(gts_id!("cf.core.graph.node.v1~"))]
pub struct GraphNodeError;

/// The field name a per-item violation is reported under: which collection,
/// which index, and the JSON pointer inside it.
fn violation_field(item: &graph_storage_sdk::models::ItemError) -> String {
    let family = match item.family {
        graph_storage_sdk::models::ItemFamily::Node => "nodes",
        graph_storage_sdk::models::ItemFamily::Edge => "edges",
    };
    format!(
        "{family}[{}]{}",
        item.index,
        item.pointer.as_deref().unwrap_or("")
    )
}

/// Per-item validation failures, every one of them, so a producer fixes a
/// whole batch in one round trip.
fn validation_error(items: &[graph_storage_sdk::models::ItemError]) -> CanonicalError {
    let Some((first, rest)) = items.split_first() else {
        return GraphNodeError::invalid_argument()
            .with_field_violation("request", "validation failed", reasons::SCHEMA_VIOLATION)
            .create();
    };
    let mut builder = GraphNodeError::invalid_argument().with_field_violation(
        violation_field(first),
        first.message.clone(),
        reasons::SCHEMA_VIOLATION,
    );
    for item in rest {
        builder = builder.with_field_violation(
            violation_field(item),
            item.message.clone(),
            reasons::SCHEMA_VIOLATION,
        );
    }
    builder.create()
}

/// The failures a caller can act on by changing the request.
fn client_correctable(error: DomainError) -> Result<CanonicalError, DomainError> {
    Ok(match error {
        DomainError::Validation { items } => validation_error(&items),
        DomainError::InvalidArgument { message } => GraphNodeError::invalid_argument()
            .with_field_violation("request", message, reasons::INVALID_ARGUMENT)
            .create(),
        DomainError::LimitCombination { message } => GraphNodeError::invalid_argument()
            .with_field_violation("request", message, reasons::LIMIT_COMBINATION)
            .create(),
        DomainError::InvalidQuery { message } => GraphNodeError::invalid_argument()
            .with_field_violation("query", message, reasons::SCHEMA_VIOLATION)
            .create(),
        DomainError::LimitExceeded { what } => GraphNodeError::out_of_range(what.clone())
            .with_field_violation("limit", what, reasons::LIMIT_EXCEEDED)
            .create(),
        DomainError::CasConflict { reason } => GraphNodeError::aborted(reason)
            .with_reason(reasons::CAS_CONFLICT)
            .create(),
        DomainError::VersionMismatch { reason } => GraphNodeError::aborted(reason)
            .with_reason(reasons::VERSION_MISMATCH)
            .create(),
        DomainError::NodeKeyTombstoned { node_key, reason } => GraphNodeError::aborted(reason)
            .with_reason(reasons::NODE_KEY_TOMBSTONED)
            .with_resource(node_key)
            .create(),
        DomainError::Serialization => {
            GraphNodeError::aborted("serialization failure under concurrent ingest")
                .with_reason(reasons::SERIALIZATION)
                .create()
        }
        // The recorded generation also travels on its own, as the whole of a
        // second violation's description: a producer that fences per subject
        // resumes from it, and should not have to parse it out of prose.
        DomainError::StaleGeneration { recorded, offered } => GraphNodeError::failed_precondition()
            .with_precondition_violation(
                "source_generation",
                format!("generation {offered} is older than the recorded {recorded}"),
                reasons::STALE_GENERATION,
            )
            .with_precondition_violation(
                "recorded_generation",
                recorded.to_string(),
                reasons::STALE_GENERATION,
            )
            .create(),
        DomainError::IdempotencyMismatch => {
            GraphNodeError::aborted("idempotency key reused with a different request")
                .with_reason(reasons::IDEMPOTENCY_MISMATCH)
                .create()
        }
        DomainError::IdempotencyExpired => GraphNodeError::failed_precondition()
            .with_precondition_violation(
                "idempotency_key",
                "receipt expired; reconcile and issue a new logical request",
                reasons::IDEMPOTENCY_KEY_EXPIRED,
            )
            .create(),
        DomainError::StaleCursor { message } => GraphNodeError::failed_precondition()
            .with_precondition_violation("cursor", message, reasons::STALE_CURSOR)
            .create(),
        other => return Err(other),
    })
}

/// Routing and capability outcomes: which implementation, if any, could have
/// served the call.
fn routing_outcome(error: DomainError) -> Result<CanonicalError, DomainError> {
    Ok(match error {
        // Unauthorized and unknown are indistinguishable by contract
        // (anti-enumeration).
        DomainError::NotFound | DomainError::AccessDenied => GraphNodeError::not_found("not found")
            .with_resource("")
            .create(),
        DomainError::ScopeUnservable { reason } => GraphNodeError::failed_precondition()
            .with_precondition_violation("scope", reason, reasons::SCOPE_UNSERVABLE)
            .create(),
        // Not `unavailable`: nothing is down and a retry cannot help. The
        // deployment has to re-embed, and the caller has to hear which
        // precondition is unmet rather than be told to wait.
        DomainError::VectorSearchUnavailable { reason } => GraphNodeError::failed_precondition()
            .with_precondition_violation(
                "embedding_space",
                reason,
                reasons::EMBEDDING_SPACE_MISMATCH,
            )
            .create(),
        // DESIGN § Error Model: `permission_denied` with
        // `SOURCE_NAMESPACE_FORBIDDEN`, "never retry; request ownership
        // transfer". Deliberately not folded into the `NotFound` /
        // `AccessDenied` arm above: anti-enumeration hides what the caller has
        // no business knowing exists, and a namespace's owner is not that.
        DomainError::SourceNamespaceForbidden { namespace } => {
            // `%namespace` is a `Display` field and `tracing` does not escape
            // one, so under the text console formatter a newline in this value
            // would be written as a newline -- a forged second record, put
            // there by the producer this line is about refusing. It is safe
            // because the value cannot contain one: `ownership::namespace_of`
            // refuses a control character where the namespace is read out of
            // the payload, and the transfer surface refuses one where it
            // arrives as a path segment. Those two are the only sources.
            tracing::info!(
                namespace = %namespace,
                "refused a write under a source namespace owned by another producer"
            );
            GraphNodeError::permission_denied()
                .with_reason(reasons::SOURCE_NAMESPACE_FORBIDDEN)
                .create()
        }
        DomainError::Unsupported { what } => GraphNodeError::unimplemented(what).create(),
        // Named, not disguised as absence: the caller was authorized for
        // this tenant, and what stops it is a fact about the tenant -- it is
        // leaving -- which no retry or change of request can fix.
        DomainError::TenantFenced { .. } => GraphNodeError::failed_precondition()
            .with_precondition_violation(
                "tenant",
                "the tenant is being offboarded",
                reasons::TENANT_FENCED,
            )
            .create(),
        DomainError::TenantNotDeleted { .. } => GraphNodeError::failed_precondition()
            .with_precondition_violation(
                "tenant",
                "the platform has not marked the tenant deleted",
                reasons::TENANT_NOT_DELETED,
            )
            .create(),
        DomainError::TenantUnknown { .. } => GraphNodeError::failed_precondition()
            .with_precondition_violation(
                "tenant",
                "the platform does not know the tenant",
                reasons::TENANT_UNKNOWN,
            )
            .create(),
        other => return Err(other),
    })
}

/// A dependency outage. The reason is a protected diagnostic: it goes to the
/// log, never into the public detail.
fn unavailable(detail: &str) -> CanonicalError {
    tracing::warn!(reason = %detail, "graph-storage dependency unavailable");
    CanonicalError::service_unavailable()
        .with_retry_after_seconds(5)
        .create()
}

fn corrupt(reason: String) -> CanonicalError {
    tracing::error!(reason = %reason, "graph-storage detected durable corruption");
    GraphNodeError::data_loss(reason).with_resource("").create()
}

/// The caller gets `unknown` and nothing else; the log gets the cause. The
/// `Display` of `DomainError::Internal` is the fixed text `internal error`,
/// so logging it, as this did, dropped the one thing an operator needs --
/// a driver error, a scope error -- and a failure that left no line in the
/// database's log either could not be placed at all.
fn unexpected(error: &DomainError) -> CanonicalError {
    match error {
        DomainError::Internal { detail } => {
            tracing::error!(detail = %logged(detail), "unexpected graph-storage failure");
        }
        other => tracing::error!(detail = %logged(other), "unexpected graph-storage failure"),
    }
    GraphNodeError::unknown("internal error").create()
}

/// Operational outcomes: a dependency, a deadline, corruption, or something
/// unforeseen. None of them is fixable by changing the request.
fn operational_outcome(error: DomainError) -> CanonicalError {
    match error {
        DomainError::Unavailable { detail } => unavailable(&detail),
        DomainError::Deadline => {
            GraphNodeError::deadline_exceeded("operation exceeded its deadline").create()
        }
        DomainError::Cancelled => GraphNodeError::cancelled().create(),
        DomainError::Corrupt { reason } => corrupt(reason),
        // The earlier classifications answered every other arm.
        ref other => unexpected(other),
    }
}

impl From<DomainError> for CanonicalError {
    fn from(error: DomainError) -> Self {
        // Three classifications, tried in order, so no failure can fall
        // through unclassified: what the caller can fix, where it could have
        // been served, and what went wrong underneath.
        client_correctable(error)
            .or_else(routing_outcome)
            .unwrap_or_else(operational_outcome)
    }
}

#[cfg(test)]
mod tests {
    use graph_storage_sdk::models::{ItemError, ItemFamily};
    use graph_storage_sdk::plugin_api::{GraphEngineError, GraphStoreError};

    use super::{CanonicalError, DomainError};
    use crate::domain::metrics::Outcome;

    /// A producer skips or purges a tombstoned key by the reason and the
    /// resource name, without reading the message.
    #[test]
    fn a_tombstoned_key_is_named_outside_the_message() {
        let problem = toolkit_canonical_errors::Problem::from(CanonicalError::from(
            DomainError::NodeKeyTombstoned {
                node_key: "comp-1".to_owned(),
                reason: "it is tombstoned".to_owned(),
            },
        ));
        let context = serde_json::to_value(&problem).expect("a problem serializes");
        assert_eq!(context["context"]["reason"], "NODE_KEY_TOMBSTONED");
        assert_eq!(context["context"]["resource_name"], "comp-1");
    }

    fn status_of(error: DomainError) -> u16 {
        CanonicalError::from(error).status_code()
    }

    /// The cause of an internal failure reaches the log -- on one line and
    /// bounded, whatever a driver put in it -- and never the caller.
    #[test]
    fn an_internal_failure_logs_its_cause_and_answers_nothing_of_it() {
        use std::sync::{Arc, Mutex};

        use tracing_subscriber::layer::SubscriberExt as _;

        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct Detail(Option<String>);
                impl tracing::field::Visit for Detail {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "detail" {
                            self.0 = Some(format!("{value:?}"));
                        }
                    }
                }
                let mut detail = Detail(None);
                event.record(&mut detail);
                self.0.lock().expect("not poisoned").extend(detail.0);
            }
        }

        let cause = format!(
            "too many arguments for query: 70002\nforged line{}",
            "x".repeat(100_000)
        );
        let captured = Captured::default();
        let answer = tracing::subscriber::with_default(
            tracing_subscriber::registry().with(captured.clone()),
            || CanonicalError::from(DomainError::internal(cause.as_str())),
        );

        let logged = captured.0.lock().expect("not poisoned").clone();
        assert_eq!(logged.len(), 1, "one line per failure");
        assert!(
            logged[0].starts_with("too many arguments for query: 70002"),
            "names the cause: {:.80}",
            logged[0]
        );
        assert!(!logged[0].contains('\n'), "a cause cannot forge a line");
        assert!(
            logged[0].len() < cause.len(),
            "bounded: {}",
            logged[0].len()
        );
        assert_eq!(answer.status_code(), 500);
        assert!(
            !format!("{answer:?}{answer}").contains("too many arguments"),
            "the caller learns nothing of the cause"
        );
    }

    /// The outcome an answered category is counted as.
    fn category_of(answered: &CanonicalError) -> Outcome {
        match answered {
            CanonicalError::InvalidArgument { .. } => Outcome::InvalidArgument,
            CanonicalError::OutOfRange { .. } => Outcome::LimitExceeded,
            CanonicalError::Aborted { .. } => Outcome::Conflict,
            CanonicalError::FailedPrecondition { .. } => Outcome::FailedPrecondition,
            CanonicalError::NotFound { .. } => Outcome::NotFound,
            CanonicalError::PermissionDenied { .. } => Outcome::PermissionDenied,
            CanonicalError::Unimplemented { .. } => Outcome::Unsupported,
            CanonicalError::ServiceUnavailable { .. } => Outcome::Unavailable,
            CanonicalError::DeadlineExceeded { .. } => Outcome::DeadlineExceeded,
            CanonicalError::Cancelled { .. } => Outcome::Cancelled,
            CanonicalError::DataLoss { .. } => Outcome::DataLoss,
            CanonicalError::Unknown { .. } => Outcome::Internal,
            other => panic!("no graph-storage failure answers {}", other.title()),
        }
    }

    /// Every variant, with the status its category fixes.
    ///
    /// Written as one table rather than a case each because the property is
    /// the mapping's totality: a variant added without a classification falls
    /// through to `unknown`/500, which is a silent 500 on a failure someone
    /// meant to be actionable.
    #[test]
    fn every_domain_failure_carries_the_status_its_category_fixes() {
        let cases: Vec<(DomainError, u16)> = vec![
            (
                DomainError::Validation {
                    items: vec![ItemError {
                        index: 0,
                        family: ItemFamily::Node,
                        gts_type: None,
                        pointer: Some("/payload/severity".to_owned()),
                        message: "not one of the accepted values".to_owned(),
                    }],
                },
                400,
            ),
            // An empty item list still has to classify as a bad request:
            // "validation failed with nothing to say" is the shape a caller
            // sees when the collection was assembled and never filled.
            (DomainError::Validation { items: Vec::new() }, 400),
            (DomainError::invalid("a message"), 400),
            (
                DomainError::limit_combination("a mode without its query"),
                400,
            ),
            (
                DomainError::InvalidQuery {
                    message: "unknown field".to_owned(),
                },
                400,
            ),
            (
                DomainError::LimitExceeded {
                    what: "depth 9 is outside 1..=5".to_owned(),
                },
                400,
            ),
            (
                DomainError::CasConflict {
                    reason: "expected version 3".to_owned(),
                },
                409,
            ),
            (
                DomainError::VersionMismatch {
                    reason: "expected version 3 of edge `e`".to_owned(),
                },
                409,
            ),
            (
                DomainError::NodeKeyTombstoned {
                    node_key: "k".to_owned(),
                    reason: "node key `k` is tombstoned".to_owned(),
                },
                409,
            ),
            (DomainError::Serialization, 409),
            (
                DomainError::StaleGeneration {
                    recorded: 7,
                    offered: 6,
                },
                400,
            ),
            (DomainError::IdempotencyMismatch, 409),
            (DomainError::IdempotencyExpired, 400),
            (
                DomainError::StaleCursor {
                    message: "minted on epoch 1, the store is on epoch 2".to_owned(),
                },
                400,
            ),
            (DomainError::NotFound, 404),
            // Denied answers exactly as absent does: anti-enumeration.
            (DomainError::AccessDenied, 404),
            (
                DomainError::SourceNamespaceForbidden {
                    namespace: "scm".to_owned(),
                },
                403,
            ),
            (
                DomainError::ScopeUnservable {
                    reason: "allow_all".to_owned(),
                },
                400,
            ),
            (
                DomainError::VectorSearchUnavailable {
                    reason: "epoch 2 != 1".to_owned(),
                },
                400,
            ),
            (
                DomainError::Unsupported {
                    what: "topology".to_owned(),
                },
                501,
            ),
            (
                DomainError::Unavailable {
                    detail: "pool exhausted".to_owned(),
                },
                503,
            ),
            (
                DomainError::TenantFenced {
                    tenant: uuid::Uuid::nil(),
                },
                400,
            ),
            (
                DomainError::TenantNotDeleted {
                    tenant: uuid::Uuid::nil(),
                },
                400,
            ),
            (
                DomainError::TenantUnknown {
                    tenant: uuid::Uuid::nil(),
                },
                400,
            ),
            (DomainError::Deadline, 504),
            (DomainError::Cancelled, 499),
            (
                DomainError::Corrupt {
                    reason: "dangling edge".to_owned(),
                },
                500,
            ),
            (DomainError::internal("a bug"), 500),
        ];
        for (error, expected) in cases {
            let rendered = error.to_string();
            // Answered as absent, counted as what it is.
            let hidden = matches!(error, DomainError::AccessDenied);
            let counted = Outcome::of_failure(&error);
            let answered = CanonicalError::from(error);
            assert_eq!(
                answered.status_code(),
                expected,
                "`{rendered}` must answer {expected}"
            );
            assert_eq!(
                counted,
                if hidden {
                    Outcome::PermissionDenied
                } else {
                    category_of(&answered)
                },
                "`{rendered}` is counted under the category it answers"
            );
        }
    }

    /// The one denial that is not disguised as absence keeps its reason: a
    /// caller told "not found" would try to create what already exists.
    #[test]
    fn a_forbidden_namespace_says_so_rather_than_reading_as_absent() {
        let error = CanonicalError::from(DomainError::SourceNamespaceForbidden {
            namespace: "scm".to_owned(),
        });
        assert_eq!(error.status_code(), 403);
        assert!(
            format!("{error:?}").contains(super::reasons::SOURCE_NAMESPACE_FORBIDDEN),
            "the stable reason travels in the machine-readable slot: {error:?}"
        );
    }

    /// A stale replacement names the generation it lost to in a slot of its
    /// own, so the producer can resume from it without parsing the message.
    #[test]
    fn a_stale_generation_carries_the_recorded_one_by_itself() {
        let error = CanonicalError::from(DomainError::StaleGeneration {
            recorded: 7,
            offered: 6,
        });
        let rendered = format!("{error:?}");
        assert!(
            rendered.contains(r#"subject: "recorded_generation", description: "7""#),
            "the recorded generation is a violation of its own: {rendered}"
        );
    }

    /// Per-item failures are reported per item, all of them, addressed by
    /// collection, index and JSON pointer -- a producer fixes a batch in one
    /// round trip, which is only possible if the second item is in there.
    #[test]
    fn every_item_of_a_failed_batch_is_reported_with_its_address() {
        let error = CanonicalError::from(DomainError::Validation {
            items: vec![
                ItemError {
                    index: 0,
                    family: ItemFamily::Node,
                    gts_type: None,
                    pointer: Some("/payload/a".to_owned()),
                    message: "first".to_owned(),
                },
                ItemError {
                    index: 3,
                    family: ItemFamily::Edge,
                    gts_type: None,
                    pointer: None,
                    message: "second".to_owned(),
                },
            ],
        });
        let rendered = format!("{error:?}");
        assert!(rendered.contains("nodes[0]/payload/a"), "{rendered}");
        assert!(rendered.contains("edges[3]"), "{rendered}");
        assert!(rendered.contains("second"), "{rendered}");
    }

    /// The store and engine errors a plugin may return all classify; an
    /// unrecognized one becomes an internal error that names itself rather
    /// than a panic.
    #[test]
    fn plugin_errors_classify_through_the_same_mapping() {
        assert_eq!(status_of(GraphStoreError::NotFound.into()), 404);
        assert_eq!(
            status_of(
                GraphStoreError::LimitExceeded {
                    what: "too many".to_owned()
                }
                .into()
            ),
            400
        );
        assert_eq!(status_of(GraphStoreError::Serialization.into()), 409);
        let fenced = CanonicalError::from(DomainError::from(GraphStoreError::TenantFenced {
            tenant: uuid::Uuid::nil(),
        }));
        assert_eq!(fenced.status_code(), 400);
        match &fenced {
            CanonicalError::FailedPrecondition { ctx, .. } => assert_eq!(
                ctx.violations
                    .first()
                    .map(|violation| violation.type_.as_str()),
                Some(crate::domain::error::reasons::TENANT_FENCED)
            ),
            other => panic!("a failed precondition, not {other:?}"),
        }
        assert_eq!(
            status_of(GraphStoreError::Unsupported { what: "snapshots" }.into()),
            501
        );
        assert_eq!(status_of(GraphEngineError::Deadline.into()), 504);
        assert_eq!(
            status_of(
                GraphEngineError::ScopeNotEnforceable {
                    reason: "tenant subtree".to_owned()
                }
                .into()
            ),
            400
        );
        assert_eq!(
            status_of(GraphEngineError::Internal("boom".to_owned()).into()),
            500
        );
    }
}
