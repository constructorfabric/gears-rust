//! Closed engine enums.
//!
//! Each enum has a stable numeric code (stored in the database) and a stable
//! wire name (used in REST and events). Codes and names are never renumbered,
//! renamed or reused. A new variant is a backward-compatible change, because
//! every decoder maps a value it does not know to `Unknown`.

/// Defines a closed enum with `code`, `from_code`, `as_str` and `parse`.
macro_rules! closed_enum {
    (
        $(#[$meta:meta])*
        $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident = $code:literal => $wire:literal, )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        pub enum $name {
            $( $(#[$vmeta])* $variant, )+
            /// A value this version of the SDK does not know.
            Unknown,
        }

        impl $name {
            /// Every known variant, in code order.
            pub const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];

            /// The stable numeric code; `None` for [`Self::Unknown`].
            #[must_use]
            pub const fn code(self) -> Option<u8> {
                match self {
                    $( Self::$variant => Some($code), )+
                    Self::Unknown => None,
                }
            }

            /// Decodes a numeric code; a code that is not known gives [`Self::Unknown`].
            #[must_use]
            pub const fn from_code(code: u8) -> Self {
                match code {
                    $( $code => Self::$variant, )+
                    _ => Self::Unknown,
                }
            }

            /// The stable wire name; `"unknown"` for [`Self::Unknown`].
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $wire, )+
                    Self::Unknown => "unknown",
                }
            }

            /// Decodes a wire name; a name that is not known gives [`Self::Unknown`].
            #[must_use]
            pub fn parse(name: &str) -> Self {
                match name {
                    $( $wire => Self::$variant, )+
                    _ => Self::Unknown,
                }
            }

            /// `true` unless this is [`Self::Unknown`].
            #[must_use]
            pub const fn is_known(self) -> bool {
                !matches!(self, Self::Unknown)
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

closed_enum! {
    /// The state of a task. Seven states are not terminal, four are terminal.
    TaskState {
        /// Waits for its `run_after` time.
        Scheduled = 1 => "scheduled",
        /// Ready to be claimed.
        Queued = 2 => "queued",
        /// Waits for predecessors, or for room under its parent's child limit.
        Blocked = 3 => "blocked",
        /// Paused by an owner or a tenant administrator.
        Paused = 4 => "paused",
        /// Claimed by a worker that has not started it yet.
        Claimed = 5 => "claimed",
        /// A worker runs it.
        Running = 6 => "running",
        /// Parked on a wait group.
        Waiting = 7 => "waiting",
        /// Ended with success or a warning.
        Completed = 10 => "completed",
        /// Ended with an error or a timeout.
        Failed = 11 => "failed",
        /// Ended by a cancel.
        Cancelled = 12 => "cancelled",
        /// Ended with a failure and parked in a dead-letter queue.
        DeadLettered = 13 => "dead_lettered",
    }
}

impl TaskState {
    /// `true` for `completed`, `failed`, `cancelled` and `dead_lettered`.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::DeadLettered
        )
    }

    /// `true` while a worker holds a lease on the task (`claimed` or `running`).
    #[must_use]
    pub const fn is_leased(self) -> bool {
        matches!(self, Self::Claimed | Self::Running)
    }

    /// `true` if a terminal task in this state may end with `code`.
    ///
    /// A task that is not terminal has no result code, so this is `false` for
    /// every state that is not terminal.
    #[must_use]
    pub const fn allows_result(self, code: TaskResultCode) -> bool {
        match self {
            Self::Completed => matches!(code, TaskResultCode::Success | TaskResultCode::Warning),
            Self::Failed | Self::DeadLettered => {
                matches!(code, TaskResultCode::Error | TaskResultCode::TimedOut)
            }
            Self::Cancelled => matches!(
                code,
                TaskResultCode::Cancelled
                    | TaskResultCode::ForciblyCancelled
                    | TaskResultCode::Superseded
                    | TaskResultCode::DependencyFailed
            ),
            _ => false,
        }
    }
}

closed_enum! {
    /// The result code of a terminal task.
    TaskResultCode {
        /// The work succeeded.
        Success = 1 => "success",
        /// The work succeeded with warnings.
        Warning = 2 => "warning",
        /// The work failed.
        Error = 3 => "error",
        /// The work was cancelled on request.
        Cancelled = 4 => "cancelled",
        /// A timeout ended the task. Set only by the engine.
        TimedOut = 5 => "timed_out",
        /// A forced cancel, or the hard retention limit, ended the task. Set only by the engine.
        ForciblyCancelled = 6 => "forcibly_cancelled",
        /// A newer task replaced this one. Set only by the engine.
        Superseded = 7 => "superseded",
        /// A predecessor failed. Set only by the engine.
        DependencyFailed = 8 => "dependency_failed",
    }
}

impl TaskResultCode {
    /// `true` if a worker may report this code. The other codes are set only
    /// by the engine.
    #[must_use]
    pub const fn worker_may_report(self) -> bool {
        matches!(
            self,
            Self::Success | Self::Warning | Self::Error | Self::Cancelled
        )
    }

    /// `true` for `success` and `warning`.
    #[must_use]
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Success | Self::Warning)
    }
}

closed_enum! {
    /// How urgent a task is. `critical` tasks are claimed before all others.
    Urgency {
        /// Claimed first. Needs the `expedite` action.
        Critical = 0 => "critical",
        /// The default.
        Normal = 1 => "normal",
    }
}

closed_enum! {
    /// The kind of a wait condition. p1 enables `timer` only.
    WaitKind {
        /// Resume at a given time.
        Timer = 1 => "timer",
        /// Resume when a matching event arrives.
        Event = 2 => "event",
        /// Resume when someone answers.
        Input = 3 => "input",
        /// Resume when the task has no child that is not terminal.
        Children = 4 => "children",
    }
}

closed_enum! {
    /// The state of one wait condition.
    WaitConditionState {
        /// Not decided yet.
        Pending = 1 => "pending",
        /// The condition was met.
        Satisfied = 2 => "satisfied",
        /// The timeout of the group fired first.
        TimedOut = 3 => "timed_out",
        /// Closed without being met.
        Cancelled = 4 => "cancelled",
    }
}

closed_enum! {
    /// How the conditions of a wait group combine.
    WaitMode {
        /// Every condition must be met.
        All = 1 => "all",
        /// One met condition is enough.
        Any = 2 => "any",
    }
}

closed_enum! {
    /// What a wait group does when its timeout fires.
    WaitTimeoutAction {
        /// The task fails.
        Fail = 1 => "fail",
        /// The task goes back to the queue.
        Resume = 2 => "resume",
    }
}

closed_enum! {
    /// The type of a durable timer.
    TimerType {
        /// Queue timeout.
        Queue = 1 => "queue",
        /// Assignment timeout (claim to start).
        Assignment = 2 => "assignment",
        /// Execution timeout (start to end).
        Execution = 3 => "execution",
        /// Heartbeat (lease) timeout.
        Heartbeat = 4 => "heartbeat",
        /// Lifetime of the task.
        Lifetime = 5 => "lifetime",
        /// SLA deadline.
        Sla = 6 => "sla",
        /// Start of a scheduled task.
        Scheduled = 7 => "scheduled",
        /// Timer wait or wait-group timeout.
        Wait = 8 => "wait",
        /// Escalation of a graceful cancel.
        CancelGrace = 9 => "cancel_grace",
        /// A cascade step.
        Cascade = 10 => "cascade",
        /// Re-check of a children wait.
        ChildrenCheck = 11 => "children_check",
        /// Admission of held children.
        ChildAdmit = 12 => "child_admit",
    }
}

closed_enum! {
    /// How a cancel treats a task that a worker holds.
    CancelMode {
        /// Ask the worker to stop. A task without a lease ends at once.
        Requested = 1 => "requested",
        /// Like `requested`, and force the cancel after the grace time.
        Graceful = 2 => "graceful",
        /// End the task now, also when it is not cancellable.
        Forced = 3 => "forced",
    }
}

closed_enum! {
    /// How the predecessors of a task combine.
    DependencyMode {
        /// Every predecessor must settle.
        All = 1 => "all",
        /// One settled predecessor is enough.
        Any = 2 => "any",
    }
}

closed_enum! {
    /// What a task does when a predecessor fails.
    PredecessorFailureAction {
        /// The task is cancelled with `dependency_failed`.
        Cancel = 1 => "cancel",
        /// The failed predecessor counts as settled.
        Ignore = 2 => "ignore",
    }
}

closed_enum! {
    /// The shape of the retry delay.
    BackoffKind {
        /// The same delay every time.
        Fixed = 1 => "fixed",
        /// The delay grows by the base delay each time.
        Linear = 2 => "linear",
        /// The delay doubles each time.
        Exponential = 3 => "exponential",
    }
}

closed_enum! {
    /// Whose fault a failure is.
    Fault {
        /// The task itself: its input or its logic.
        Task = 1 => "task",
        /// The worker or its environment.
        Worker = 2 => "worker",
    }
}

closed_enum! {
    /// The kind of a queue.
    QueueKind {
        /// A queue that workers claim from.
        Standard = 1 => "standard",
        /// A queue that only parks dead-lettered tasks.
        DeadLetter = 2 => "dead_letter",
    }
}

closed_enum! {
    /// The dispatch order inside one queue.
    QueueOrder {
        /// Priority, then age.
        Fifo = 1 => "fifo",
        /// One task per tenant in turn.
        RoundRobin = 2 => "round_robin",
    }
}

closed_enum! {
    /// The sort order of a search.
    SearchOrder {
        /// Newest created first.
        CreatedDesc = 1 => "created_desc",
        /// Newest finished first; only for terminal tasks.
        FinishedDesc = 2 => "finished_desc",
    }
}

closed_enum! {
    /// How much of each task a search returns.
    DetailLevel {
        /// Identity and state only.
        Tiny = 1 => "tiny",
        /// The fields a list view needs.
        Short = 2 => "short",
        /// Short, with progress and result.
        Long = 3 => "long",
        /// Everything, with payloads.
        Full = 4 => "full",
    }
}

closed_enum! {
    /// The type of a task event. The wire name is the camelCase short name.
    TaskEventType {
        /// The task was created.
        TaskCreated = 1 => "taskCreated",
        /// The task became ready to be claimed.
        TaskQueued = 2 => "taskQueued",
        /// A worker claimed the task.
        TaskClaimed = 3 => "taskClaimed",
        /// The worker started the task.
        TaskStarted = 4 => "taskStarted",
        /// The task completed.
        TaskCompleted = 5 => "taskCompleted",
        /// The task failed.
        TaskFailed = 6 => "taskFailed",
        /// A cancel was requested.
        TaskCancelRequested = 7 => "taskCancelRequested",
        /// The task was cancelled.
        TaskCancelled = 8 => "taskCancelled",
        /// The task was paused.
        TaskPaused = 9 => "taskPaused",
        /// The task was resumed after a pause.
        TaskUnpaused = 10 => "taskUnpaused",
        /// The worker saved a checkpoint.
        TaskCheckpointed = 11 => "taskCheckpointed",
        /// The worker reported progress.
        TaskProgressed = 12 => "taskProgressed",
        /// The task was parked on a wait group.
        TaskWaiting = 13 => "taskWaiting",
        /// The task left a wait.
        TaskResumed = 14 => "taskResumed",
        /// The task will run again after a backoff.
        TaskRetrying = 15 => "taskRetrying",
        /// The task was given to another worker.
        TaskReassigned = 16 => "taskReassigned",
        /// The task was moved to a dead-letter queue.
        TaskDeadLettered = 17 => "taskDeadLettered",
        /// A timeout ended the task.
        TaskTimedOut = 18 => "taskTimedOut",
        /// The SLA deadline passed.
        SlaBreached = 19 => "slaBreached",
        /// A wait condition was set.
        WaitConditionSet = 20 => "waitConditionSet",
        /// A wait condition was met.
        WaitConditionSatisfied = 21 => "waitConditionSatisfied",
        /// A wait group timed out.
        WaitTimedOut = 22 => "waitTimedOut",
        /// A worker was blacklisted.
        WorkerBlacklisted = 23 => "workerBlacklisted",
        /// The runtime configuration changed.
        ConfigUpdated = 24 => "configUpdated",
        /// A queue was held.
        QueueHeld = 25 => "queueHeld",
        /// A queue was released.
        QueueReleased = 26 => "queueReleased",
        /// The name of a task changed. History only: never published.
        TaskRenamed = 27 => "taskRenamed",
        /// The notes of a task changed. History only: never published.
        TaskNotesUpdated = 28 => "taskNotesUpdated",
    }
}

impl TaskEventType {
    /// Whether events of this type are published to the Event Broker. The
    /// others are written to the history of the task only.
    #[must_use]
    pub fn is_published(self) -> bool {
        self.is_known() && !matches!(self, Self::TaskRenamed | Self::TaskNotesUpdated)
    }

    /// The `snake_case` segment of the event's GTS type name, for example
    /// `task_created`. `None` for [`Self::Unknown`] and for a type that is
    /// not published.
    #[must_use]
    pub fn gts_segment(self) -> Option<String> {
        if !self.is_published() {
            return None;
        }
        let mut out = String::new();
        for ch in self.as_str().chars() {
            if ch.is_ascii_uppercase() {
                out.push('_');
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
        }
        Some(out)
    }
}
