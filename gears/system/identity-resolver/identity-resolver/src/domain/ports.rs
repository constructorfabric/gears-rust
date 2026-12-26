//! Port for the metrics of the resolver. Every label is an enum: a metric has no
//! id of a user, a tenant or a group.

use std::time::Duration;

use toolkit_macros::domain_model;

/// The operation of a call.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// `get_direct_group_ids`.
    GetDirectGroupIds,
    /// `get_group_state`.
    GetGroupState,
    /// `get_users`.
    GetUsers,
    /// `get_groups`.
    GetGroups,
    /// `is_user_in_tenant`.
    IsUserInTenant,
}

impl Operation {
    /// The label value, also the name in log lines.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::GetDirectGroupIds => "get_direct_group_ids",
            Self::GetGroupState => "get_group_state",
            Self::GetUsers => "get_users",
            Self::GetGroups => "get_groups",
            Self::IsUserInTenant => "is_user_in_tenant",
        }
    }
}

/// How a call ended.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The caller got an answer.
    Answered,
    /// The request had wrong ids or no viewer. The plugin was not called.
    InvalidRequest,
    /// The plugin said that the viewer may not use the operation.
    Denied,
    /// The provider did not accept the credential of the viewer, or there was none.
    ViewerUnauthenticated,
    /// No plugin is selected.
    NoPlugin,
    /// The plugin did not answer within the time limit.
    PluginTimeout,
    /// The plugin said that it cannot answer now: an outage of its source.
    PluginUnavailable,
    /// The plugin gave any other error: a defect of the plugin.
    PluginError,
    /// The plugin panicked.
    PluginPanic,
    /// The plugin gave an answer that breaks the contract.
    InvalidAnswer,
}

impl Outcome {
    /// The label value.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::InvalidRequest => "invalid_request",
            Self::Denied => "denied",
            Self::ViewerUnauthenticated => "viewer_unauthenticated",
            Self::NoPlugin => "no_plugin",
            Self::PluginTimeout => "plugin_timeout",
            Self::PluginUnavailable => "plugin_unavailable",
            Self::PluginError => "plugin_error",
            Self::PluginPanic => "plugin_panic",
            Self::InvalidAnswer => "invalid_answer",
        }
    }
}

/// Sink for the metrics of the resolver.
pub trait ResolverMetrics: Send + Sync {
    /// Records one finished call and how long it took. A call that the caller
    /// dropped is not finished.
    fn record_call(&self, operation: Operation, outcome: Outcome, took: Duration);
}
