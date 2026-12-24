use std::collections::HashMap;
use std::num::NonZeroUsize;

use authz_resolver_sdk::plugin_api::BatchConcurrency;
use authz_resolver_sdk::{
    Action, AuthZResolverPluginClient, DenyReason, EvaluationBatchRequest, EvaluationRequest,
    EvaluationRequestContext, EvaluationsSemantic, Resource, Subject,
};
use uuid::Uuid;

use crate::config::OrdersTestAuthZPluginConfig;
use crate::domain::{Policy, Service};

const PRODUCER: &str = "0e0e0000-0000-4000-8000-000000000005";
const EVENT_TYPE: &str = "gts.cf.core.events.event_type.v1~";

fn service() -> Service {
    let config: OrdersTestAuthZPluginConfig = serde_saphyr::from_str(
        r#"
unconditional_grants:
  - id: "producer-event-type"
    subject: { id: "0e0e0000-0000-4000-8000-000000000005" }
    resource_type: "gts.cf.core.events.event_type.v1~"
    action: "produce"
"#,
    )
    .expect("test policy YAML parses");
    Service::new(Policy::compile(&config).expect("test policy compiles"))
        .with_batch_concurrency(BatchConcurrency::new(NonZeroUsize::MIN, 1))
}

fn request(action: &str) -> EvaluationRequest {
    EvaluationRequest {
        subject: Subject {
            id: Uuid::parse_str(PRODUCER).expect("test UUID literal"),
            subject_type: None,
            properties: HashMap::new(),
        },
        action: Action {
            name: action.to_owned(),
        },
        resource: Resource {
            resource_type: EVENT_TYPE.to_owned(),
            id: None,
            properties: HashMap::new(),
        },
        context: EvaluationRequestContext {
            tenant_context: None,
            token_scopes: Vec::new(),
            require_constraints: false,
            capabilities: Vec::new(),
            supported_properties: Vec::new(),
            bearer_token: None,
        },
    }
}

#[tokio::test]
async fn a_batch_answers_each_item_as_a_single_evaluation_with_coded_denials() {
    let service = service();
    let plugin: &dyn AuthZResolverPluginClient = &service;
    let items = [request("produce"), request("consume"), request("produce")];

    let batch =
        EvaluationBatchRequest::from_requests(items.to_vec(), EvaluationsSemantic::ExecuteAll);
    let results = plugin.evaluate_batch(&batch).await.unwrap();

    assert_eq!(results.len(), items.len());
    for (item, result) in items.iter().zip(&results) {
        let single = plugin.evaluate(item.clone()).await.unwrap();
        assert_eq!(result.decision, single.decision);
    }
    let decisions: Vec<bool> = results.iter().map(|r| r.decision).collect();
    assert_eq!(decisions, [true, false, true]);
    assert_eq!(
        results[1].context.deny_reason.as_ref().unwrap().error_code,
        DenyReason::INSUFFICIENT_PERMISSIONS
    );
}

#[tokio::test]
async fn deny_on_first_deny_stops_after_the_first_denial() {
    let service = service();
    let plugin: &dyn AuthZResolverPluginClient = &service;
    let batch = EvaluationBatchRequest::from_requests(
        vec![request("produce"), request("consume"), request("produce")],
        EvaluationsSemantic::DenyOnFirstDeny,
    );

    let results = plugin.evaluate_batch(&batch).await.unwrap();

    let decisions: Vec<bool> = results.iter().map(|r| r.decision).collect();
    assert_eq!(decisions, [true, false]);
}
