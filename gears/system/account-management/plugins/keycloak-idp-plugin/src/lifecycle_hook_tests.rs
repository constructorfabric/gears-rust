//! Failure mapping of the principal-lifecycle hook. The hook's Keycloak
//! calls are covered with the tenant facade in `tenant_facade_tests.rs`.

use super::*;

fn kc_rest(status: KcStatusKind) -> PluginError {
    PluginError::KcRest {
        method: "PUT",
        path_template: "/admin/realms/{realm}".into(),
        status,
        body_first_2kb: String::new(),
    }
}

#[test]
fn transient_failures_are_retryable() {
    for err in [
        kc_rest(KcStatusKind::Http(503)),
        kc_rest(KcStatusKind::Http(429)),
        kc_rest(KcStatusKind::Timeout),
        kc_rest(KcStatusKind::Transport),
        // A 2xx whose body could not be read.
        kc_rest(KcStatusKind::Http(200)),
        PluginError::CredStoreRead {
            detail: "openbao warming up".into(),
        },
    ] {
        let shown = err.to_string();
        assert!(
            matches!(
                translate_hook_failure(&err),
                PrincipalLifecycleHookError::Retryable { .. }
            ),
            "{shown}"
        );
    }
}

#[test]
fn failures_a_retry_cannot_fix_are_terminal() {
    for err in [
        kc_rest(KcStatusKind::Http(400)),
        PluginError::BootstrapPermsMissing {
            realm: "realm-x".into(),
        },
        PluginError::Config {
            detail: "bad".into(),
        },
    ] {
        let shown = err.to_string();
        assert!(
            matches!(
                translate_hook_failure(&err),
                PrincipalLifecycleHookError::Terminal { .. }
            ),
            "{shown}"
        );
    }
}
