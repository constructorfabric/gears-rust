//! GTS identifiers of the Task Engine.
//!
//! The single source of the identifier strings for the engine's base types,
//! well-known instances, permissions and event types. The JSON documents are
//! under `gears/task-engine/docs/schemas/`; a test checks that both agree.

use toolkit_gts::gts_id;

use crate::enums::TaskEventType;

/// Base type of every task type. Also the resource type of a task.
pub const TASK_TYPE: &str = gts_id!("cf.core.tasks.task.v1~");
/// Base type of every queue. Also the resource type of a queue.
pub const QUEUE_TYPE: &str = gts_id!("cf.core.tasks.queue.v1~");
/// Base type of every task entry type.
pub const ENTRY_TYPE: &str = gts_id!("cf.core.tasks.entry.v1~");

/// The queue used when a create names none.
pub const DEFAULT_QUEUE: &str = gts_id!("cf.core.tasks.queue.v1~cf.core.tasks.default.v1");
/// The queue of the platform's own tasks.
pub const SYSTEM_QUEUE: &str = gts_id!("cf.core.tasks.queue.v1~cf.core.tasks.system.v1");
/// The default dead-letter queue (p2).
pub const DEAD_LETTER_QUEUE: &str = gts_id!("cf.core.tasks.queue.v1~cf.core.tasks.dead_letter.v1");

/// Built-in entry type: a note.
pub const ENTRY_NOTE: &str = gts_id!("cf.core.tasks.entry.v1~cf.core.tasks.entry_note.v1~");
/// Built-in entry type: a piece of work done.
pub const ENTRY_WORK: &str = gts_id!("cf.core.tasks.entry.v1~cf.core.tasks.entry_work.v1~");
/// Built-in entry type: an issue.
pub const ENTRY_ISSUE: &str = gts_id!("cf.core.tasks.entry.v1~cf.core.tasks.entry_issue.v1~");
/// Built-in entry type: a measurement.
pub const ENTRY_MEASUREMENT: &str =
    gts_id!("cf.core.tasks.entry.v1~cf.core.tasks.entry_measurement.v1~");
/// Built-in entry type: an observation.
pub const ENTRY_OBSERVATION: &str =
    gts_id!("cf.core.tasks.entry.v1~cf.core.tasks.entry_observation.v1~");

/// The topic all task events are published to.
pub const TASK_EVENTS_TOPIC: &str = gts_id!("cf.core.events.topic.v1~cf.core.tasks.task_events.v1");
/// The consumer group the engine uses for event waits (p2).
pub const TASK_ENGINE_CONSUMER_GROUP: &str =
    gts_id!("cf.core.events.consumer_group.v1~cf.core.tasks.task_engine.v1");

/// Base type of every event, owned by the Event Broker.
pub const EVENT_BASE_TYPE: &str = gts_id!("cf.core.events.event.v1~");
/// The vendor, package and namespace of the engine's own event types.
pub const EVENT_NAMESPACE: &str = "cf.core.tasks.";

/// The GTS identifier of a task event type; `None` for an unknown type.
#[must_use]
pub fn event_type_id(event: TaskEventType) -> Option<String> {
    event
        .gts_segment()
        .map(|segment| format!("{EVENT_BASE_TYPE}{EVENT_NAMESPACE}{segment}.v1~"))
}

/// A permission of the Task Engine: one action on one resource type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Permission {
    /// GTS identifier of the permission instance.
    pub id: &'static str,
    /// The resource type the action applies to.
    pub resource_type: &'static str,
    /// The action name sent to the PDP.
    pub action: &'static str,
}

/// Defines the permission constants and the list of all of them.
macro_rules! permissions {
    ( $( $(#[$meta:meta])* $name:ident = ($suffix:literal, $resource:ident, $action:literal), )+ ) => {
        $(
            $(#[$meta])*
            pub const $name: Permission = Permission {
                id: gts_id!($suffix),
                resource_type: $resource,
                action: $action,
            };
        )+

        /// Every permission of the Task Engine.
        pub const PERMISSIONS: &[Permission] = &[ $( $name, )+ ];
    };
}

permissions! {
    /// Create a task.
    TASK_CREATE = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_create.v1", TASK_TYPE, "create"),
    /// Read a task, its entries, events and wait conditions.
    TASK_READ = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_read.v1", TASK_TYPE, "read"),
    /// Claim tasks and make every worker call on a claimed task.
    TASK_CLAIM = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_claim.v1", TASK_TYPE, "claim"),
    /// Cancel a task.
    TASK_CANCEL = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_cancel.v1", TASK_TYPE, "cancel"),
    /// Pause and resume a task.
    TASK_PAUSE = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_pause.v1", TASK_TYPE, "pause"),
    /// Retry a failed task by hand.
    TASK_RETRY = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_retry.v1", TASK_TYPE, "retry"),
    /// Change the name, the notes and other fields that do not change how the task runs.
    TASK_UPDATE = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_update.v1", TASK_TYPE, "update"),
    /// Answer an input wait (p2).
    TASK_RESOLVE = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_resolve.v1", TASK_TYPE, "resolve"),
    /// Create a `critical` task.
    TASK_EXPEDITE = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_expedite.v1", TASK_TYPE, "expedite"),
    /// Look up a running task from a resource gear.
    TASK_LOOKUP = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_lookup.v1", TASK_TYPE, "lookup"),
    /// Trash and restore a task (p2).
    TASK_DELETE = ("cf.toolkit.authz.permission.v1~cf.task_engine._.task_delete.v1", TASK_TYPE, "delete"),
    /// Administer tasks.
    TASKS_ADMIN = ("cf.toolkit.authz.permission.v1~cf.task_engine._.tasks_admin.v1", TASK_TYPE, "admin"),
    /// Read queues.
    QUEUE_READ = ("cf.toolkit.authz.permission.v1~cf.task_engine._.queue_read.v1", QUEUE_TYPE, "read"),
    /// Hold and release a queue, and change its settings.
    QUEUE_CONFIGURE = ("cf.toolkit.authz.permission.v1~cf.task_engine._.queue_configure.v1", QUEUE_TYPE, "configure"),
}
