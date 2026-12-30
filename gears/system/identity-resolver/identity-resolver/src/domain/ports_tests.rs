use super::*;
use crate::domain::DomainError;

/// The labels are in dashboards and alerts, and the reasons in log queries: each is
/// pinned here.
#[test]
fn every_label_and_reason_stays_as_it_is() {
    let operations = [Operation::GetUsers, Operation::IsUserInTenant];
    assert_eq!(
        operations.map(Operation::as_label),
        ["get_users", "is_user_in_tenant"]
    );

    let outcomes = [
        Outcome::Answered,
        Outcome::InvalidRequest,
        Outcome::Denied,
        Outcome::ViewerUnauthenticated,
        Outcome::NoPlugin,
        Outcome::PluginTimeout,
        Outcome::PluginUnavailable,
        Outcome::PluginError,
        Outcome::PluginPanic,
        Outcome::InvalidAnswer,
    ];
    assert_eq!(
        outcomes.map(Outcome::as_label),
        [
            "answered",
            "invalid_request",
            "denied",
            "viewer_unauthenticated",
            "no_plugin",
            "plugin_timeout",
            "plugin_unavailable",
            "plugin_error",
            "plugin_panic",
            "invalid_answer",
        ]
    );

    let gts_id = || "an-instance".to_owned();
    let reasons = [
        DomainError::StartingUp,
        DomainError::RegistryUnavailable,
        DomainError::RegistryFailed,
        DomainError::PluginNotFound,
        DomainError::InvalidPluginInstance { gts_id: gts_id() },
        DomainError::PluginNotBound { gts_id: gts_id() },
    ];
    assert_eq!(
        reasons.map(|reason| reason.reason()),
        [
            "starting_up",
            "registry_unavailable",
            "registry_failed",
            "plugin_not_found",
            "invalid_plugin_instance",
            "plugin_not_bound",
        ]
    );
}
