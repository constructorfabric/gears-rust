use std::collections::HashSet;

use serde_json::json;
use task_engine_sdk::TaskEventType;
use task_engine_sdk::gts::PERMISSIONS;
use time::OffsetDateTime;

use super::*;
use crate::config::TaskEngineConfig;
use crate::domain::events::{Actor, NewEvent};
use crate::infra::storage::event_log::{EventLog, EventLogError};
use crate::test_support::pdp::{Mode, TestPdp};
use crate::test_support::{ctx_of, inmem_provider};

const EXPORT: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~";
const DEFAULT: &str = "gts.cf.core.tasks.queue.v1~cf.core.tasks.default.v1";

fn authorizer(mode: Mode) -> (Authorizer, Arc<TestPdp>) {
    let pdp = Arc::new(TestPdp::new(mode));
    (Authorizer::new(pdp.clone()), pdp)
}

#[test]
fn every_action_has_a_published_permission() {
    let published: HashSet<(&str, &str)> = PERMISSIONS
        .iter()
        .map(|permission| (permission.resource_type, permission.action))
        .collect();
    for action in TaskAction::ALL {
        assert!(
            published.contains(&(TASK_TYPE, action.as_str())),
            "task {}",
            action.as_str()
        );
    }
    for action in QueueAction::ALL {
        assert!(
            published.contains(&(QUEUE_TYPE, action.as_str())),
            "queue {}",
            action.as_str()
        );
    }
    // And no permission is published for an action the engine never asks for.
    assert_eq!(
        published.len(),
        TaskAction::ALL.len() + QueueAction::ALL.len()
    );
    let names: HashSet<&str> = TaskAction::ALL.iter().map(|a| a.as_str()).collect();
    assert_eq!(names.len(), TaskAction::ALL.len());
}

#[tokio::test]
async fn a_decision_names_the_action_the_resource_and_its_properties() {
    let (authorizer, pdp) = authorizer(Mode::OwnTenant);
    let (subject, tenant, task) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::now_v7());
    let worker = Uuid::new_v4();
    let ctx = ctx_of(subject, tenant);
    authorizer
        .task(
            &ctx,
            TaskAction::Cancel,
            TaskTarget {
                task_id: Some(task),
                owner_tenant_id: Some(tenant),
                task_type: Some(EXPORT),
                type_ref: Some(Uuid::new_v4()),
                queue: Some(DEFAULT),
                queue_ref: Some(Uuid::new_v4()),
                created_by: Some(subject),
                owner_id: None,
                assignee_subject: Some(worker),
            },
        )
        .await
        .expect("allowed");
    let seen = pdp.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].action, "cancel");
    // One task is asked about as its own type, so that a policy can be
    // written for one type; a permission on the base type covers it too.
    assert_eq!(seen[0].resource_type, EXPORT);
    assert_eq!(seen[0].resource_id, Some(task));
    // The properties have the names a policy is written with (DESIGN §3.3).
    assert_eq!(
        seen[0].properties,
        vec![
            format!("assignee_subject={worker}"),
            format!("created_by={subject}"),
            format!("owner_tenant_id={tenant}"),
            format!("queue_id={DEFAULT}"),
            format!("type_id={EXPORT}"),
        ]
    );
    // And a policy may limit one task by any of these.
    assert_eq!(
        seen[0].supported,
        [
            "owner_tenant_id",
            "id",
            "owner_id",
            "type_id",
            "queue_id",
            "assignee_subject",
            "created_by"
        ]
    );
    assert!(seen[0].require_constraints);
}

#[tokio::test]
async fn many_tasks_are_asked_about_as_the_base_type_and_may_be_limited_as_one_task() {
    let (authorizer, pdp) = authorizer(Mode::OwnTenant);
    let tenant = Uuid::new_v4();
    let ctx = ctx_of(Uuid::new_v4(), tenant);
    // A claim from one queue: the queue goes along, and no task is named.
    let claim = authorizer
        .tasks(&ctx, TaskAction::Claim, Some(DEFAULT))
        .await
        .expect("allowed");
    // A search names nothing at all.
    authorizer
        .tasks(&ctx, TaskAction::Read, None)
        .await
        .expect("allowed");
    let seen = pdp.seen();
    assert_eq!(seen[0].action, "claim");
    assert_eq!(seen[0].properties, vec![format!("queue_id={DEFAULT}")]);
    assert_eq!(seen[1].action, "read");
    assert!(seen[1].properties.is_empty());
    for asked in &seen {
        assert_eq!(asked.resource_type, TASK_TYPE);
        assert_eq!(asked.resource_id, None);
        // A policy may limit many tasks by everything it may limit one
        // task by: the rows the tasks are chosen from have a column for
        // each (DESIGN §3.3).
        assert_eq!(
            asked.supported,
            [
                "owner_tenant_id",
                "id",
                "owner_id",
                "type_id",
                "queue_id",
                "assignee_subject",
                "created_by"
            ]
        );
        assert!(asked.require_constraints);
    }
    // A plain answer needs no name from the registry, and both scopes
    // are the tenant of the caller.
    assert!(claim.names().is_empty());
    let scopes = claim.bound(&HashMap::new()).expect("usable");
    assert_eq!(scopes.tasks(), scopes.rows());
    assert!(
        scopes
            .tasks()
            .contains_uuid(pep_properties::OWNER_TENANT_ID, tenant)
    );
}

/// The answer of a decision point about many tasks, as written here.
fn answer(of: Vec<Vec<ScopeFilter>>) -> ManyTasks {
    ManyTasks {
        scope: alternatives(of),
    }
}

#[test]
fn the_names_in_an_answer_about_many_tasks_become_the_references_the_rows_keep() {
    let known = Known::new();
    let tenant = || is(pep_properties::OWNER_TENANT_ID, known.tenant);
    let other_type = "gts.cf.core.tasks.task.v1~acme.app.jobs.other.v1~";
    let many = answer(vec![
        vec![
            tenant(),
            ScopeFilter::r#in(PROP_TYPE_ID, vec![EXPORT.into(), other_type.into()]),
            is(PROP_QUEUE_ID, DEFAULT),
        ],
        // The same type again, and a queue named by its reference.
        vec![
            tenant(),
            is(PROP_TYPE_ID, EXPORT),
            is(PROP_QUEUE_ID, known.queue_ref),
        ],
    ]);
    // Each name once, with its kind; a reference is no name.
    assert_eq!(
        many.names(),
        vec![
            (Named::TaskType, EXPORT.to_owned()),
            (Named::TaskType, other_type.to_owned()),
            (Named::Queue, DEFAULT.to_owned()),
        ]
    );

    // The registry knows the first type and the queue, and not the second
    // type: that name matches no task, and the rest of the limit stays.
    let references = HashMap::from([
        ((Named::TaskType, EXPORT.to_owned()), known.type_ref),
        ((Named::Queue, DEFAULT.to_owned()), known.queue_ref),
    ]);
    let scopes = many.bound(&references).expect("usable");
    let [first, second] = scopes.tasks().constraints() else {
        panic!("two alternatives: {scopes:?}");
    };
    assert_eq!(
        first.filters(),
        [
            tenant(),
            ScopeFilter::in_uuids(PROP_TYPE_ID, vec![known.type_ref]),
            ScopeFilter::in_uuids(PROP_QUEUE_ID, vec![known.queue_ref]),
        ]
    );
    assert_eq!(
        second.filters(),
        [
            tenant(),
            ScopeFilter::in_uuids(PROP_TYPE_ID, vec![known.type_ref]),
            ScopeFilter::in_uuids(PROP_QUEUE_ID, vec![known.queue_ref]),
        ]
    );
    // No name is left for the database: the columns are UUIDs.
    assert!(
        scopes
            .tasks()
            .constraints()
            .iter()
            .flat_map(ScopeConstraint::filters)
            .flat_map(|filter| filter.values().iter().cloned().collect::<Vec<_>>())
            .all(|value| matches!(value, ScopeValue::Uuid(_)))
    );
    // A name of a type is not the name of a queue.
    let crossed = HashMap::from([((Named::Queue, EXPORT.to_owned()), known.type_ref)]);
    let nothing = answer(vec![vec![tenant(), is(PROP_TYPE_ID, EXPORT)]])
        .bound(&crossed)
        .expect("usable");
    assert!(nothing.tasks().is_deny_all());
}

#[test]
fn an_answer_about_many_tasks_has_one_scope_for_the_tasks_and_one_for_their_other_rows() {
    let known = Known::new();
    let tenant = || is(pep_properties::OWNER_TENANT_ID, known.tenant);
    let none = HashMap::new();

    // "The tasks the caller created, in its tenant."
    let scopes = answer(vec![vec![tenant(), is(PROP_CREATED_BY, known.creator)]])
        .bound(&none)
        .expect("usable");
    // The tasks are chosen under the policy in full.
    assert!(scopes.tasks().has_property(PROP_CREATED_BY));
    assert!(scopes.tasks().contains_uuid(PROP_CREATED_BY, known.creator));
    // The other rows of a chosen task have no such column: they are
    // found by the tenant, and by nothing the policy did not say.
    let [rows] = scopes.rows().constraints() else {
        panic!("one alternative: {scopes:?}");
    };
    assert_eq!(rows.filters(), [tenant()]);

    // Every property a policy may limit tasks by stays in the scope of
    // the tasks, and none of them in the scope of the rows.
    for limit in [
        is(PROP_OWNER_ID, known.owner),
        is(PROP_ASSIGNEE_SUBJECT, known.worker),
        is(PROP_TYPE_ID, known.type_ref),
        is(PROP_QUEUE_ID, known.queue_ref),
        is(pep_properties::RESOURCE_ID, known.task),
    ] {
        let property = limit.property().to_owned();
        let scopes = answer(vec![vec![tenant(), limit]])
            .bound(&none)
            .expect("usable");
        assert!(scopes.tasks().has_property(&property), "{property}");
        assert!(!scopes.rows().has_property(&property), "{property}");
        assert!(
            scopes
                .rows()
                .contains_uuid(pep_properties::OWNER_TENANT_ID, known.tenant)
        );
    }

    // A limit on the tenant of another kind is the database's to apply,
    // in both scopes.
    let subtree = || {
        ScopeFilter::in_tenant_subtree(pep_properties::OWNER_TENANT_ID, known.tenant, true, vec![])
    };
    let scopes = answer(vec![vec![subtree(), is(PROP_CREATED_BY, known.creator)]])
        .bound(&none)
        .expect("usable");
    assert_eq!(scopes.rows().constraints()[0].filters(), [subtree()]);

    // An answer without any limit stays one, for both.
    let open = ManyTasks {
        scope: AccessScope::allow_all(),
    }
    .bound(&none)
    .expect("usable");
    assert!(open.tasks().is_unconstrained());
    assert!(open.rows().is_unconstrained());
}

#[test]
fn a_limit_on_many_tasks_the_database_cannot_check_gives_no_task() {
    let known = Known::new();
    let tenant = || is(pep_properties::OWNER_TENANT_ID, known.tenant);
    let none = HashMap::new();

    // A value that is no UUID where the column is one, a name the
    // registry gave no reference for, a pattern, a limit the engine would
    // have to look up, and a property the rows have no column for: the
    // alternative matches no task, and is never widened.
    for unusable in [
        is(PROP_CREATED_BY, "somebody"),
        is(PROP_OWNER_ID, 7_i64),
        is(PROP_TYPE_ID, EXPORT),
        is(PROP_TYPE_ID, "gts.cf.core.tasks.task.v1~acme.app.jobs.*"),
        ScopeFilter::in_group_typed(PROP_OWNER_ID, EXPORT, vec![known.owner.into()]),
        is("department", "sales"),
    ] {
        let scopes = answer(vec![vec![tenant(), unusable.clone()]])
            .bound(&none)
            .unwrap_or_else(|error| panic!("{unusable:?}: {error}"));
        assert!(scopes.tasks().is_deny_all(), "{unusable:?}");
        assert!(scopes.rows().is_deny_all(), "{unusable:?}");

        // Another alternative still gives what it covers, and no more.
        let scopes = answer(vec![
            vec![tenant(), unusable.clone()],
            vec![tenant(), is(PROP_CREATED_BY, known.creator)],
        ])
        .bound(&none)
        .expect("usable");
        let [only] = scopes.tasks().constraints() else {
            panic!("one alternative: {scopes:?}");
        };
        assert_eq!(
            only.filters(),
            [
                tenant(),
                ScopeFilter::in_uuids(PROP_CREATED_BY, vec![known.creator])
            ]
        );
    }

    // A name the registry knows is still no subject and no task: the
    // reference of a type or a queue is never put in another column.
    let named = HashMap::from([
        ((Named::TaskType, EXPORT.to_owned()), known.type_ref),
        ((Named::Queue, EXPORT.to_owned()), known.queue_ref),
    ]);
    for property in [
        PROP_CREATED_BY,
        PROP_OWNER_ID,
        PROP_ASSIGNEE_SUBJECT,
        pep_properties::RESOURCE_ID,
    ] {
        let scopes = answer(vec![vec![tenant(), is(property, EXPORT)]])
            .bound(&named)
            .expect("usable");
        assert!(scopes.tasks().is_deny_all(), "{property}");
    }

    // Values of both kinds in one limit: the usable ones are kept.
    let mixed = ScopeFilter::r#in(
        PROP_CREATED_BY,
        vec!["somebody".into(), known.creator.into()],
    );
    let scopes = answer(vec![vec![tenant(), mixed]])
        .bound(&none)
        .expect("usable");
    assert_eq!(
        scopes.tasks().constraints()[0].filters()[1],
        ScopeFilter::in_uuids(PROP_CREATED_BY, vec![known.creator])
    );
}

#[test]
fn an_answer_about_many_tasks_that_names_no_tenant_cannot_be_used() {
    let known = Known::new();
    let none = HashMap::new();
    // "The tasks this subject created", in whatever tenant. The other
    // rows of a task are found by the tenant alone, so the engine cannot
    // apply this. It is a fault of the answer, and no refusal.
    let nowhere = answer(vec![vec![is(PROP_CREATED_BY, known.creator)]]);
    assert_eq!(nowhere.bound(&none), Err(AuthzError::Failed));

    // Beside an alternative that names a tenant it is left out.
    let scopes = answer(vec![
        vec![is(PROP_CREATED_BY, known.creator)],
        vec![
            is(pep_properties::OWNER_TENANT_ID, known.tenant),
            is(PROP_TYPE_ID, known.type_ref),
        ],
    ])
    .bound(&none)
    .expect("the second alternative");
    assert_eq!(scopes.tasks().constraints().len(), 1);
    assert!(scopes.tasks().has_property(PROP_TYPE_ID));
    assert!(!scopes.tasks().has_property(PROP_CREATED_BY));

    // An alternative that matches no task is not one that names no
    // tenant: the answer is an empty one.
    let empty = answer(vec![vec![is(PROP_CREATED_BY, "somebody")]])
        .bound(&none)
        .expect("usable");
    assert!(empty.tasks().is_deny_all());
}

#[tokio::test]
async fn a_queue_is_asked_about_by_a_property_and_never_named_without_a_tenant() {
    let (authorizer, pdp) = authorizer(Mode::OwnTenant);
    let tenant = Uuid::new_v4();
    let ctx = ctx_of(Uuid::new_v4(), tenant);
    // The test decision point refuses, as the tenant-tree one does, a
    // request that names a resource and not its tenant. The engine knows no
    // tenant of a queue, so it must not name the queue as the resource.
    for action in QueueAction::ALL {
        let scope = authorizer
            .queue(&ctx, action, Some(DEFAULT))
            .await
            .expect("a queue the caller may see");
        assert!(scope.contains_uuid(pep_properties::OWNER_TENANT_ID, tenant));
    }
    for asked in pdp.seen() {
        assert_eq!(asked.resource_type, QUEUE_TYPE);
        assert_eq!(asked.resource_id, None);
        assert_eq!(asked.properties, vec![format!("queue_id={DEFAULT}")]);
        // The scope goes into the task tables, where `id` is a task: a
        // queue is limited by tenant and by nothing else.
        assert_eq!(asked.supported, vec!["owner_tenant_id".to_owned()]);
    }
    // A policy that gives a subject some queues only still decides.
    pdp.refuse_queue(DEFAULT);
    assert_eq!(
        authorizer
            .queue(&ctx, QueueAction::Read, Some(DEFAULT))
            .await,
        Err(AuthzError::Denied)
    );
    assert!(
        authorizer
            .queue(&ctx, QueueAction::Read, None)
            .await
            .is_ok(),
        "the list of queues names no queue"
    );
}

#[tokio::test]
async fn a_task_is_named_only_together_with_its_tenant() {
    let (authorizer, pdp) = authorizer(Mode::OwnTenant);
    let (tenant, task) = (Uuid::new_v4(), Uuid::now_v7());
    let ctx = ctx_of(Uuid::new_v4(), tenant);

    // The engine has not read the task yet, so it does not know its tenant.
    // It asks what the caller may read; the scope then finds the row or not.
    let scope = authorizer
        .task(
            &ctx,
            TaskAction::Read,
            TaskTarget {
                task_id: Some(task),
                ..TaskTarget::default()
            },
        )
        .await
        .expect("a decision point that needs the tenant of a named task still answers");
    assert!(!scope.is_unconstrained());
    assert_eq!(pdp.seen()[0].resource_id, None);
    // No statement of the call will match a task. Whatever the policy
    // limits tasks by, the scope fits every table: it names tenants only.
    pdp.limit(PROP_CREATED_BY, Uuid::new_v4().to_string());
    let scope = authorizer
        .task(
            &ctx,
            TaskAction::Read,
            TaskTarget {
                task_id: Some(task),
                ..TaskTarget::default()
            },
        )
        .await
        .expect("answered");
    assert!(!scope.has_property(PROP_CREATED_BY));
    assert!(scope.contains_uuid(pep_properties::OWNER_TENANT_ID, tenant));
    pdp.unlimited();
    let asked_before = pdp.seen().len();

    // With the tenant, the task is named.
    authorizer
        .task(
            &ctx,
            TaskAction::Read,
            TaskTarget {
                task_id: Some(task),
                owner_tenant_id: Some(tenant),
                ..TaskTarget::default()
            },
        )
        .await
        .expect("allowed");
    assert_eq!(pdp.seen()[asked_before].resource_id, Some(task));
}

#[tokio::test]
async fn a_refusal_and_an_outage_are_told_apart_and_both_stop_the_call() {
    let (authorizer, pdp) = authorizer(Mode::Deny);
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let target = TaskTarget::default();
    assert_eq!(
        authorizer.task(&ctx, TaskAction::Read, target).await,
        Err(AuthzError::Denied)
    );
    assert_eq!(
        authorizer.queue(&ctx, QueueAction::Read, None).await,
        Err(AuthzError::Denied)
    );

    // A decision point that was not reached may answer later: `503`.
    pdp.set_mode(Mode::Fail);
    assert_eq!(
        authorizer.task(&ctx, TaskAction::Read, target).await,
        Err(AuthzError::Unavailable)
    );
    // One that answers with a fault of its own will not: `500`, and no
    // caller is told to try again.
    pdp.set_mode(Mode::Broken);
    assert_eq!(
        authorizer.task(&ctx, TaskAction::Read, target).await,
        Err(AuthzError::Failed)
    );

    // One refused action does not refuse the others.
    pdp.set_mode(Mode::OwnTenant);
    pdp.refuse("claim");
    assert_eq!(
        authorizer.task(&ctx, TaskAction::Claim, target).await,
        Err(AuthzError::Denied)
    );
    assert!(
        authorizer
            .task(&ctx, TaskAction::Read, target)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn the_scope_of_a_decision_limits_the_rows() {
    let (authorizer, _pdp) = authorizer(Mode::OwnTenant);
    let db = inmem_provider().await;
    let conn = db.conn().expect("a connection");
    let log = EventLog::new(&TaskEngineConfig::default());
    let (tenant_a, tenant_b) = (Uuid::new_v4(), Uuid::new_v4());
    let (task_a, task_b) = (Uuid::now_v7(), Uuid::now_v7());
    let event = |task, tenant| NewEvent {
        task_id: Some(task),
        tenant_id: tenant,
        event_type: TaskEventType::TaskCreated,
        actor: Actor::Engine,
        data: json!({}),
        at: OffsetDateTime::now_utc(),
    };
    let scope_a = authorizer
        .tasks(&ctx_of(Uuid::new_v4(), tenant_a), TaskAction::Read, None)
        .await
        .expect("allowed")
        .bound(&HashMap::new())
        .expect("usable")
        .rows()
        .clone();
    let scope_b = authorizer
        .tasks(&ctx_of(Uuid::new_v4(), tenant_b), TaskAction::Read, None)
        .await
        .expect("allowed")
        .bound(&HashMap::new())
        .expect("usable")
        .rows()
        .clone();

    log.append(&conn, &scope_a, event(task_a, tenant_a))
        .await
        .expect("own tenant");
    log.append(&conn, &scope_b, event(task_b, tenant_b))
        .await
        .expect("own tenant");
    // A caller cannot write into another tenant, whatever the code passes.
    let refused = log.append(&conn, &scope_a, event(task_b, tenant_b)).await;
    assert!(matches!(refused, Err(EventLogError::Scope(_))));

    // A's scope reads A's history and finds nothing under B's task.
    assert_eq!(
        log.list(&conn, &scope_a, task_a, None, None)
            .await
            .expect("read")
            .events
            .len(),
        1
    );
    assert!(
        log.list(&conn, &scope_a, task_b, None, None)
            .await
            .expect("read")
            .events
            .is_empty()
    );
    // The engine's own scope reads both.
    let engine = engine_scope(EngineScopeReason::Retention);
    assert_eq!(
        log.list(&conn, &engine, task_b, None, None)
            .await
            .expect("read")
            .events
            .len(),
        1
    );
}

#[test]
fn a_creator_check_counts_only_when_the_engine_can_evaluate_it() {
    use toolkit_security::{ScopeConstraint, ScopeFilter};

    let (tenant, other_tenant) = (Uuid::new_v4(), Uuid::new_v4());
    let (resource, other_resource) = (Uuid::new_v4(), Uuid::new_v4());
    let scope = |filters: Vec<ScopeFilter>| AccessScope::single(ScopeConstraint::new(filters));
    let tenant_is = |id: Uuid| ScopeFilter::in_uuids(pep_properties::OWNER_TENANT_ID, vec![id]);
    let id_is = |id: Uuid| ScopeFilter::in_uuids(pep_properties::RESOURCE_ID, vec![id]);

    // An allow without constraints, and constraints on what the engine sent.
    assert!(proves(&AccessScope::allow_all(), tenant, None));
    assert!(proves(
        &scope(vec![tenant_is(tenant)]),
        tenant,
        Some(resource)
    ));
    assert!(proves(
        &scope(vec![tenant_is(tenant), id_is(resource)]),
        tenant,
        Some(resource)
    ));
    assert!(proves(
        &scope(vec![ScopeFilter::in_tenant_subtree(
            pep_properties::OWNER_TENANT_ID,
            tenant,
            true,
            Vec::new(),
        )]),
        tenant,
        Some(resource)
    ));

    // Another tenant, another resource, a resource the engine cannot
    // compare, a subtree it would have to read, a property only the owning
    // gear knows, and a refusal.
    for (refused, resource_id) in [
        (scope(vec![tenant_is(other_tenant)]), Some(resource)),
        (
            scope(vec![tenant_is(tenant), id_is(other_resource)]),
            Some(resource),
        ),
        (scope(vec![tenant_is(tenant), id_is(resource)]), None),
        (
            scope(vec![ScopeFilter::in_tenant_subtree(
                pep_properties::OWNER_TENANT_ID,
                other_tenant,
                true,
                Vec::new(),
            )]),
            Some(resource),
        ),
        (
            scope(vec![
                tenant_is(tenant),
                ScopeFilter::in_uuids(pep_properties::OWNER_ID, vec![Uuid::new_v4()]),
            ]),
            Some(resource),
        ),
        (AccessScope::deny_all(), Some(resource)),
    ] {
        assert!(!proves(&refused, tenant, resource_id), "{refused:?}");
    }
}

/// What the engine knows of the task of the tests below.
struct Known {
    tenant: Uuid,
    task: Uuid,
    type_ref: Uuid,
    queue_ref: Uuid,
    creator: Uuid,
    owner: Uuid,
    worker: Uuid,
}

impl Known {
    fn new() -> Self {
        Self {
            tenant: Uuid::new_v4(),
            task: Uuid::now_v7(),
            type_ref: Uuid::new_v4(),
            queue_ref: Uuid::new_v4(),
            creator: Uuid::new_v4(),
            owner: Uuid::new_v4(),
            worker: Uuid::new_v4(),
        }
    }

    fn target(&self) -> TaskTarget<'static> {
        TaskTarget {
            task_id: Some(self.task),
            owner_tenant_id: Some(self.tenant),
            task_type: Some(EXPORT),
            type_ref: Some(self.type_ref),
            queue: Some(DEFAULT),
            queue_ref: Some(self.queue_ref),
            created_by: Some(self.creator),
            owner_id: Some(self.owner),
            assignee_subject: Some(self.worker),
        }
    }
}

fn alternatives(of: Vec<Vec<toolkit_security::ScopeFilter>>) -> AccessScope {
    AccessScope::from_constraints(of.into_iter().map(ScopeConstraint::new).collect())
}

fn is(property: &str, value: impl Into<ScopeValue>) -> ScopeFilter {
    ScopeFilter::eq(property, value)
}

#[test]
fn a_limit_on_a_property_of_the_task_is_decided_on_the_task_the_engine_read() {
    let known = Known::new();
    let target = known.target();
    let tenant = || is(pep_properties::OWNER_TENANT_ID, known.tenant);

    // Each property, by the value the task has: the permit holds.
    for held in [
        is(PROP_CREATED_BY, known.creator),
        is(PROP_OWNER_ID, known.owner),
        is(PROP_ASSIGNEE_SUBJECT, known.worker),
        // A type and a queue are named by their GTS identifier, as the
        // request names them, or by the registry reference the rows keep.
        is(PROP_TYPE_ID, EXPORT),
        is(PROP_TYPE_ID, known.type_ref),
        is(PROP_QUEUE_ID, DEFAULT),
        is(PROP_QUEUE_ID, known.queue_ref),
        ScopeFilter::r#in(
            PROP_CREATED_BY,
            vec![Uuid::new_v4().into(), known.creator.into()],
        ),
    ] {
        let settled = settle(
            alternatives(vec![vec![tenant(), held.clone()]]),
            known.tenant,
            &target,
        )
        .unwrap_or_else(|error| panic!("{held:?}: {error}"));
        // What is left for the database is the tenant of the task: a
        // column every table of the engine has.
        let [only] = settled.constraints() else {
            panic!("one alternative: {settled:?}");
        };
        assert_eq!(
            only.filters(),
            [tenant(), tenant()],
            "the limit of the policy and the tie to the tenant of the task"
        );
    }

    // Another value, a value the engine does not know, a limit it would
    // have to look up, and a property it never offered: the policy does
    // not cover the task.
    let nobody = TaskTarget {
        owner_id: None,
        assignee_subject: None,
        ..target
    };
    for (missed, asked) in [
        (is(PROP_CREATED_BY, Uuid::new_v4()), target),
        (is(PROP_OWNER_ID, known.creator), target),
        (is(PROP_ASSIGNEE_SUBJECT, known.owner), target),
        (
            is(
                PROP_TYPE_ID,
                "gts.cf.core.tasks.task.v1~acme.app.jobs.other.v1~",
            ),
            target,
        ),
        (
            is(PROP_TYPE_ID, "gts.cf.core.tasks.task.v1~acme.app.jobs.*"),
            target,
        ),
        (is(PROP_QUEUE_ID, known.type_ref), target),
        (is(PROP_OWNER_ID, known.owner), nobody),
        (is(PROP_ASSIGNEE_SUBJECT, known.worker), nobody),
        (
            ScopeFilter::in_group_typed(PROP_OWNER_ID, EXPORT, vec![known.owner.into()]),
            target,
        ),
        (is("department", "sales"), target),
        (
            is(PROP_CREATED_BY, known.creator.to_string().as_str()),
            target,
        ),
    ] {
        assert_eq!(
            settle(
                alternatives(vec![vec![tenant(), missed.clone()]]),
                known.tenant,
                &asked
            ),
            Err(AuthzError::Denied),
            "{missed:?}"
        );
    }
}

#[test]
fn the_alternatives_of_a_policy_are_settled_one_by_one() {
    let known = Known::new();
    let target = known.target();
    let tenant = || is(pep_properties::OWNER_TENANT_ID, known.tenant);

    // An answer with no limit on a property of the task is not touched:
    // the database checks all of it.
    let plain = alternatives(vec![vec![tenant()]]);
    assert_eq!(settle(plain.clone(), known.tenant, &target), Ok(plain));

    // "The whole tenant for an administrator, or the tasks the caller
    // created": the first alternative stays as it is, the second is tied
    // to the task.
    let both = settle(
        alternatives(vec![
            vec![tenant()],
            vec![is(PROP_CREATED_BY, known.creator)],
        ]),
        known.tenant,
        &target,
    )
    .expect("covered");
    assert_eq!(both.constraints().len(), 2);
    assert_eq!(both.constraints()[0].filters(), [tenant()]);

    // An alternative with one limit that holds and one that does not is
    // dropped as a whole; the other alternative decides.
    let other_tenant = Uuid::new_v4();
    let mixed = settle(
        alternatives(vec![
            vec![
                tenant(),
                is(PROP_CREATED_BY, known.creator),
                is(
                    PROP_QUEUE_ID,
                    "gts.cf.core.tasks.queue.v1~acme.app.jobs.other.v1",
                ),
            ],
            vec![is(pep_properties::OWNER_TENANT_ID, other_tenant)],
        ]),
        known.tenant,
        &target,
    )
    .expect("the second alternative is left");
    assert_eq!(
        mixed.constraints()[0].filters(),
        [is(pep_properties::OWNER_TENANT_ID, other_tenant)]
    );
    assert_eq!(mixed.constraints().len(), 1);

    // A permit that names no tenant, only the creator. Taking the limit
    // away must not leave "every task of every tenant": what is left is
    // tied to the tenant of the task.
    for only_one in [
        is(PROP_CREATED_BY, known.creator),
        is(PROP_TYPE_ID, EXPORT),
        is(PROP_ASSIGNEE_SUBJECT, known.worker),
    ] {
        let settled =
            settle(alternatives(vec![vec![only_one]]), known.tenant, &target).expect("covered");
        assert!(!settled.is_unconstrained());
        assert_eq!(
            settled.constraints()[0].filters(),
            [is(pep_properties::OWNER_TENANT_ID, known.tenant)]
        );
    }
}

#[tokio::test]
async fn a_policy_for_owners_lets_the_creator_in_and_nobody_else() {
    let (authorizer, pdp) = authorizer(Mode::OwnTenant);
    let known = Known::new();
    let ctx = ctx_of(known.creator, known.tenant);
    pdp.limit(PROP_CREATED_BY, known.creator.to_string());

    let scope = authorizer
        .task(&ctx, TaskAction::Cancel, known.target())
        .await
        .expect("the creator may");
    assert!(scope.contains_uuid(pep_properties::OWNER_TENANT_ID, known.tenant));
    assert!(!scope.has_property(PROP_CREATED_BY));

    // The same policy, asked about a task somebody else created.
    let of_another = TaskTarget {
        created_by: Some(Uuid::new_v4()),
        ..known.target()
    };
    assert_eq!(
        authorizer.task(&ctx, TaskAction::Cancel, of_another).await,
        Err(AuthzError::Denied)
    );

    // A policy for one task type, named as the decision point names it.
    pdp.unlimited();
    pdp.limit(PROP_TYPE_ID, EXPORT);
    assert!(
        authorizer
            .task(&ctx, TaskAction::Read, known.target())
            .await
            .is_ok()
    );
    let other_type = TaskTarget {
        task_type: Some("gts.cf.core.tasks.task.v1~acme.app.jobs.other.v1~"),
        type_ref: Some(Uuid::new_v4()),
        ..known.target()
    };
    assert_eq!(
        authorizer.task(&ctx, TaskAction::Read, other_type).await,
        Err(AuthzError::Denied)
    );
}

#[tokio::test]
async fn an_answer_the_engine_cannot_use_is_a_failure_and_no_refusal() {
    let (authorizer, pdp) = authorizer(Mode::OwnTenant);
    let known = Known::new();
    let ctx = ctx_of(known.creator, known.tenant);

    // A limit on a property the engine did not offer, for many tasks
    // and for one.
    pdp.limit("department", "sales");
    assert_eq!(
        authorizer.tasks(&ctx, TaskAction::Read, None).await,
        Err(AuthzError::Failed)
    );
    assert_eq!(
        authorizer
            .task(&ctx, TaskAction::Claim, known.target())
            .await,
        Err(AuthzError::Failed)
    );

    // A permit without the constraints the engine asked for.
    pdp.unlimited();
    pdp.set_mode(Mode::Plain);
    assert_eq!(
        authorizer
            .task(&ctx, TaskAction::Claim, known.target())
            .await,
        Err(AuthzError::Failed)
    );
    assert_eq!(
        authorizer.queue(&ctx, QueueAction::Read, None).await,
        Err(AuthzError::Failed)
    );

    // A failure is no permission and no refusal: `500`, never `403`.
    let answered = task_engine_sdk::TaskEngineError::from(crate::domain::error::DomainError::from(
        AuthzError::Failed,
    ));
    assert_eq!(answered.status_code(), 500);
}

fn verdict(resource_id: &str) -> Verdict {
    Verdict {
        resource_type: "gts.acme.app.reports.report.v1~".to_owned(),
        resource_id: resource_id.to_owned(),
        action: "read".to_owned(),
    }
}

#[tokio::test]
async fn a_creator_check_is_a_decision_for_the_tenant_of_the_task_alone() {
    let (authorizer, pdp) = authorizer(Mode::Plain);
    let (subject, tenant, report) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let ctx = ctx_of(subject, tenant);

    // A decision point that says a plain "yes", with no constraint: the
    // check asks for a decision and not for the rows of a query, so that
    // is a proof (DESIGN §3.3 Creator authority).
    authorizer
        .creator(&ctx, tenant, &verdict(&report.to_string()))
        .await
        .expect("a plain yes proves the check");
    // A resource that is named by something else than a UUID.
    authorizer
        .creator(&ctx, tenant, &verdict("monthly-report"))
        .await
        .expect("a plain yes proves the check");

    let seen = pdp.seen();
    for asked in &seen {
        assert!(!asked.require_constraints, "a decision, not a query");
        // The tenant of the task only, with barriers respected.
        assert_eq!(asked.tenant_context, Some((tenant, true, true)));
        assert_eq!(asked.action, "read");
        assert_eq!(asked.resource_type, "gts.acme.app.reports.report.v1~");
    }
    assert_eq!(seen[0].resource_id, Some(report));
    assert_eq!(
        seen[0].properties,
        vec![format!("owner_tenant_id={tenant}")]
    );
    assert_eq!(seen[1].resource_id, None);
    assert_eq!(
        seen[1].properties,
        vec![
            format!("owner_tenant_id={tenant}"),
            "resource_id=monthly-report".to_owned()
        ]
    );

    // With constraints the engine can evaluate, as before; with one it
    // cannot, the check is not proved.
    pdp.set_mode(Mode::OwnTenant);
    authorizer
        .creator(&ctx, tenant, &verdict(&report.to_string()))
        .await
        .expect("the tenant of the task");
    pdp.limit(pep_properties::OWNER_ID, Uuid::new_v4().to_string());
    // The engine did not offer `owner_id` for the resource of another
    // gear: only that gear could tell, so the check is not proved.
    assert_eq!(
        authorizer
            .creator(&ctx, tenant, &verdict(&report.to_string()))
            .await,
        Err(AuthzError::Denied)
    );
    pdp.unlimited();
    pdp.set_mode(Mode::Deny);
    assert_eq!(
        authorizer
            .creator(&ctx, tenant, &verdict(&report.to_string()))
            .await,
        Err(AuthzError::Denied)
    );
}

#[test]
fn a_limit_on_the_task_itself_is_decided_on_the_task_and_kept_out_of_the_rows() {
    let known = Known::new();
    let target = known.target();
    let tenant = || is(pep_properties::OWNER_TENANT_ID, known.tenant);

    // The history and the tenant counters have no task column: a limit on
    // `id` in their statements would match no row.
    let settled = settle(
        alternatives(vec![vec![
            tenant(),
            is(pep_properties::RESOURCE_ID, known.task),
        ]]),
        known.tenant,
        &target,
    )
    .expect("this task");
    assert!(!settled.has_property(pep_properties::RESOURCE_ID));
    assert!(settled.contains_uuid(pep_properties::OWNER_TENANT_ID, known.tenant));

    let other = settle(
        alternatives(vec![vec![
            tenant(),
            is(pep_properties::RESOURCE_ID, Uuid::now_v7()),
        ]]),
        known.tenant,
        &target,
    );
    assert_eq!(other, Err(AuthzError::Denied));

    // A task that is not there yet (a create) has no identifier to decide
    // on: the limit stays where it was.
    let new = TaskTarget {
        task_id: None,
        ..known.target()
    };
    let kept = settle(
        alternatives(vec![vec![
            tenant(),
            is(pep_properties::RESOURCE_ID, known.task),
        ]]),
        known.tenant,
        &new,
    )
    .expect("untouched");
    assert!(kept.has_property(pep_properties::RESOURCE_ID));
}

#[test]
fn a_limit_the_engine_cannot_decide_is_no_refusal() {
    let known = Known::new();
    // The registry gave the engine no name for the type of the task (the
    // caller cannot see the type): the name is the reference.
    let reference = known.type_ref.to_string();
    let unnamed = TaskTarget {
        task_type: Some(&reference),
        ..known.target()
    };
    let tenant = || is(pep_properties::OWNER_TENANT_ID, known.tenant);

    // "This type", by its name: the engine cannot tell.
    let by_name = settle(
        alternatives(vec![vec![tenant(), is(PROP_TYPE_ID, EXPORT)]]),
        known.tenant,
        &unnamed,
    );
    assert_eq!(by_name, Err(AuthzError::Failed));
    // By its reference it can.
    settle(
        alternatives(vec![vec![tenant(), is(PROP_TYPE_ID, known.type_ref)]]),
        known.tenant,
        &unnamed,
    )
    .expect("the type of the task");
    // An alternative that is decided, and holds, is enough.
    settle(
        alternatives(vec![
            vec![tenant(), is(PROP_TYPE_ID, EXPORT)],
            vec![tenant(), is(PROP_CREATED_BY, known.creator)],
        ]),
        known.tenant,
        &unnamed,
    )
    .expect("the creator");
    // A limit that is known not to hold in the same alternative settles it.
    let refused = settle(
        alternatives(vec![vec![
            tenant(),
            is(PROP_TYPE_ID, EXPORT),
            is(PROP_CREATED_BY, Uuid::new_v4()),
        ]]),
        known.tenant,
        &unnamed,
    );
    assert_eq!(refused, Err(AuthzError::Denied));
}

#[tokio::test]
async fn a_creator_check_the_engine_cannot_evaluate_refuses_the_create() {
    // "The reports of this department": only the gear that owns the
    // reports can tell. For a creator check that is a refusal (DESIGN
    // §3.3 Creator authority), where a call about a task fails with it.
    let (authorizer, pdp) = authorizer(Mode::OwnTenant);
    let tenant = Uuid::new_v4();
    let ctx = ctx_of(Uuid::new_v4(), tenant);
    pdp.limit("department", "sales");
    let refused = authorizer
        .creator(&ctx, tenant, &verdict(&Uuid::new_v4().to_string()))
        .await;
    assert_eq!(refused, Err(AuthzError::Denied));
}

#[tokio::test]
async fn the_creator_checks_of_a_task_are_asked_several_at_a_time() {
    let (authorizer, pdp) = authorizer(Mode::OwnTenant);
    let tenant = Uuid::new_v4();
    let ctx = ctx_of(Uuid::new_v4(), tenant);
    let asked: Vec<Verdict> = (0..20)
        .map(|_| verdict(&Uuid::new_v4().to_string()))
        .collect();

    authorizer
        .creators(&ctx, tenant, &asked)
        .await
        .expect("all proved");
    assert_eq!(pdp.seen().len(), 20, "every check is asked");
    // Eight at a time: more than one, and not all twenty.
    assert_eq!(CREATOR_CHECKS_AT_ONCE, 8);
    assert_eq!(pdp.most_at_once(), 8);

    // One check that is refused refuses the task.
    pdp.refuse("read");
    assert_eq!(
        authorizer.creators(&ctx, tenant, &asked).await,
        Err(AuthzError::Denied)
    );
    // No check, no question.
    let before = pdp.seen().len();
    authorizer
        .creators(&ctx, tenant, &[])
        .await
        .expect("nothing to prove");
    assert_eq!(pdp.seen().len(), before);
}

#[test]
fn an_answer_no_statement_applies_is_decided_on_the_tenant_of_the_task() {
    let known = Known::new();
    let target = known.target();
    let tenant = |id: Uuid| ScopeFilter::in_uuids(pep_properties::OWNER_TENANT_ID, vec![id]);
    let elsewhere = Uuid::new_v4();

    // The tenant of the task, alone or as one alternative of several.
    assert!(super::covers(
        &alternatives(vec![vec![tenant(known.tenant)]]),
        &target
    ));
    assert!(super::covers(
        &alternatives(vec![vec![tenant(elsewhere)], vec![tenant(known.tenant)]]),
        &target
    ));
    assert!(super::covers(&AccessScope::allow_all(), &target));
    // Another tenant only: the caller has the right, and not here.
    assert!(!super::covers(
        &alternatives(vec![vec![tenant(elsewhere)]]),
        &target
    ));
    // Every limit of an alternative must hold: the tenant that `settle`
    // adds does not stand in for the one the policy named.
    assert!(!super::covers(
        &alternatives(vec![vec![tenant(elsewhere), tenant(known.tenant)]]),
        &target
    ));
    // A limit on the task is decided on the task, when there is one.
    let this_task = |id: Uuid| vec![tenant(known.tenant), is(pep_properties::RESOURCE_ID, id)];
    assert!(super::covers(
        &alternatives(vec![this_task(known.task)]),
        &target
    ));
    assert!(!super::covers(
        &alternatives(vec![this_task(Uuid::new_v4())]),
        &target
    ));
    let new_task = TaskTarget {
        task_id: None,
        ..target
    };
    assert!(!super::covers(
        &alternatives(vec![this_task(known.task)]),
        &new_task
    ));
    // A limit without values, a limit on anything else, and no
    // alternative at all cover nothing.
    assert!(!super::covers(
        &alternatives(vec![vec![ScopeFilter::in_tenant_subtree(
            pep_properties::OWNER_TENANT_ID,
            known.tenant,
            true,
            vec![]
        )]]),
        &target
    ));
    assert!(!super::covers(
        &alternatives(vec![vec![
            tenant(known.tenant),
            is(PROP_CREATED_BY, known.creator)
        ]]),
        &target
    ));
    assert!(!super::covers(&AccessScope::deny_all(), &target));
}

#[test]
fn a_limit_on_the_queue_is_decided_for_a_read_of_one_queue() {
    let known = Known::new();
    let tenant = || is(pep_properties::OWNER_TENANT_ID, known.tenant);
    let other_queue = Uuid::new_v4();
    let queue = |id: Uuid| ScopeFilter::in_uuids(PROP_QUEUE_ID, vec![id]);
    let of = |scope: AccessScope| TaskScopes::new(scope).in_queue(known.queue_ref);

    // The limit names the queue: it says nothing more, and goes.
    let named = of(alternatives(vec![vec![
        tenant(),
        queue(known.queue_ref),
        is(PROP_CREATED_BY, known.creator),
    ]]));
    assert_eq!(
        named.tasks(),
        &alternatives(vec![vec![tenant(), is(PROP_CREATED_BY, known.creator)]])
    );
    assert_eq!(named.rows(), &alternatives(vec![vec![tenant()]]));
    // Two queues with answers that differ by that limit only get one scope.
    let for_other = TaskScopes::new(alternatives(vec![vec![tenant(), queue(other_queue)]]))
        .in_queue(other_queue);
    let for_this = of(alternatives(vec![vec![tenant(), queue(known.queue_ref)]]));
    assert_eq!(for_other, for_this);
    // The limit names another queue: the alternative covers no task here.
    let two = of(alternatives(vec![
        vec![tenant(), queue(other_queue)],
        vec![tenant(), is(PROP_TYPE_ID, known.type_ref)],
    ]));
    assert_eq!(
        two.tasks(),
        &alternatives(vec![vec![tenant(), is(PROP_TYPE_ID, known.type_ref)]])
    );
    let none = of(alternatives(vec![vec![tenant(), queue(other_queue)]]));
    assert!(none.tasks().is_deny_all());
    assert!(none.rows().is_deny_all());
    // An alternative with nothing but the limit keeps it.
    let alone = alternatives(vec![vec![queue(known.queue_ref)]]);
    assert_eq!(of(alone.clone()).tasks(), &alone);
    // No limit on a queue: nothing changes.
    let plain = alternatives(vec![vec![tenant()]]);
    assert_eq!(of(plain.clone()).tasks(), &plain);
}

/// Where the production code makes a scope without a tenant, as
/// `(file, what, times)`. It is the list of DESIGN §2.1 ("`allow_all()` on
/// request paths — the complete list"): a new place belongs in both.
const WITHOUT_A_TENANT: &[(&str, &str, usize)] = &[
    // The two functions that make such a scope.
    ("domain/authz.rs", "allow_all()", 2),
    ("domain/authz.rs", "untenanted_scope()", 1),
    // The shared look at a whole queue of a claim that found nothing, and
    // the check that an entry of the ready index is not that look.
    ("domain/service/claim.rs", "EngineScopeReason::Dispatch", 2),
    // The read before the decision, and the depth sample of a create.
    (
        "domain/service/tasks.rs",
        "EngineScopeReason::DepthSample",
        1,
    ),
    ("domain/service/tasks.rs", "EngineScopeReason::Prefetch", 1),
    // The heartbeat, the read before the decision, and the three steps
    // that take a task from a worker who lost its access.
    ("domain/service/work.rs", "EngineScopeReason::Heartbeat", 1),
    ("domain/service/work.rs", "EngineScopeReason::Prefetch", 1),
    ("domain/service/work.rs", "EngineScopeReason::Revocation", 3),
    // Statements on tables that have no tenant column.
    ("infra/storage/claim_store.rs", "untenanted_scope()", 6),
    ("infra/storage/counters.rs", "untenanted_scope()", 3),
    ("infra/storage/queue_store.rs", "untenanted_scope()", 4),
    ("infra/storage/task_store.rs", "untenanted_scope()", 3),
    ("infra/storage/timers.rs", "untenanted_scope()", 1),
];

/// The files of the engine's own work: its timers, scans and cleanup run
/// for every tenant, so each of their statements is under the engine scope.
const BACKGROUND: &[&str] = &["domain/service/background.rs", "infra/leadership.rs"];

fn sources(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source directory") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|kind| kind == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn a_scope_without_a_tenant_is_made_only_where_the_design_lists_it() {
    use std::collections::BTreeMap;

    const REASONS: &[&str] = &[
        "Timers",
        "LeaseScan",
        "Retention",
        "Reconciliation",
        "Heartbeat",
        "Revocation",
        "Dispatch",
        "DepthSample",
        "Prefetch",
    ];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &mut files);
    assert!(files.len() > 50, "the sources were found: {}", files.len());

    let mut seen: BTreeMap<(String, String), usize> = BTreeMap::new();
    for path in files {
        let name = path
            .strip_prefix(&root)
            .expect("under src")
            .to_string_lossy()
            .replace('\\', "/");
        if name.ends_with("_tests.rs") || name == "test_support.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("a source file");
        let code = text
            .lines()
            .map(str::trim_start)
            .filter(|line| !line.starts_with("//"));
        for line in code {
            let mut marks = vec!["allow_all()".to_owned(), "untenanted_scope()".to_owned()];
            // The file that defines the reasons names each of them.
            if name != "domain/authz.rs" && !BACKGROUND.contains(&name.as_str()) {
                marks.extend(
                    REASONS
                        .iter()
                        .map(|reason| format!("EngineScopeReason::{reason}")),
                );
            }
            for mark in marks {
                let times = line.matches(mark.as_str()).count();
                if times > 0 {
                    *seen.entry((name.clone(), mark)).or_default() += times;
                }
            }
        }
    }

    let listed: BTreeMap<(String, String), usize> = WITHOUT_A_TENANT
        .iter()
        .map(|(file, what, times)| (((*file).to_owned(), (*what).to_owned()), *times))
        .collect();
    assert_eq!(
        seen, listed,
        "a scope without a tenant is made in a place that DESIGN 2.1 does not list, or a listed \
         place is gone: change the list there and here together"
    );
}

#[tokio::test]
async fn a_decision_point_that_is_not_found_yet_is_unavailable() {
    // The decision point runs in another process and the wiring has not
    // given its client yet; when it has, the same authorizer uses it.
    let hub = Arc::new(toolkit::client_hub::ClientHub::new());
    let wired = Arc::clone(&hub);
    let authorizer = Authorizer::over(authz_resolver_sdk::pep::PolicyEnforcer::from_hub(
        Arc::clone(&hub),
    ))
    .wired_when(move || {
        wired
            .get::<dyn authz_resolver_sdk::AuthZResolverApi>()
            .is_ok()
    });
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    assert_eq!(
        authorizer.queue(&ctx, QueueAction::Read, None).await,
        Err(AuthzError::Unavailable)
    );

    let pdp: Arc<dyn authz_resolver_sdk::AuthZResolverApi> =
        Arc::new(TestPdp::new(Mode::OwnTenant));
    hub.register::<dyn authz_resolver_sdk::AuthZResolverApi>(pdp);
    assert!(
        authorizer
            .queue(&ctx, QueueAction::Read, None)
            .await
            .is_ok()
    );
}
