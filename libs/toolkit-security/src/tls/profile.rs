//! The listener rule of the secure installation profile (ADR-0013, "Secure
//! installation profile"; #6292), shared by every inter-process listener:
//! `oop_http`, api-gateway's internal listener and grpc-hub.

use std::net::SocketAddr;

use super::bundle::BetweenProcesses;
use super::server::ClientAuth;

/// Why an inter-process listener breaks the secure profile, or `None`.
///
/// `bind` is the TCP bind address (`None` for a UDS, a named pipe or no
/// listener) and `client_auth` the `client_auth` of the listener's `tls`
/// block (`None` without one). The rules:
///
/// - `client_auth: optional` is refused on every listener: it exists for the
///   rollout, which the profile marks as finished.
/// - A listener bound to a loopback address, a UDS or a named pipe is exempt
///   from everything else, in every mode.
/// - `none`: any other listener is refused; the profile then allows only a
///   single-host installation on loopback.
/// - `native`: any other listener needs `tls` with `client_auth: required`.
/// - `mesh`: nothing more; the mode checks already refuse `tls` there.
///
/// The message names the rule, not the setting; the caller prefixes the
/// config path of the listener.
#[must_use]
pub fn secure_profile_listener_violation(
    mode: BetweenProcesses,
    bind: Option<SocketAddr>,
    client_auth: Option<ClientAuth>,
) -> Option<&'static str> {
    if client_auth == Some(ClientAuth::Optional) {
        return Some(
            "`client_auth: optional` is refused under the secure profile (tls.secure_profile): \
             it is a rollout setting; use `required`",
        );
    }
    let local = bind.is_none_or(|addr| addr.ip().is_loopback());
    if local {
        return None;
    }
    match mode {
        BetweenProcesses::None => Some(
            "the secure profile (tls.secure_profile) with `tls.between_processes: none` allows \
             only inter-process listeners bound to a loopback address, a UDS or a named pipe; \
             set `tls.between_processes` to native or mesh, or bind loopback",
        ),
        BetweenProcesses::Native if client_auth != Some(ClientAuth::Required) => Some(
            "the secure profile (tls.secure_profile) with `tls.between_processes: native` needs \
             `client_auth: required` on every inter-process listener that is not bound to \
             loopback",
        ),
        BetweenProcesses::Native | BetweenProcesses::Mesh => None,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn addr(s: &str) -> Option<SocketAddr> {
        s.parse().ok()
    }

    /// The listener matrix of the secure profile.
    #[test]
    fn listener_matrix() {
        use BetweenProcesses::{Mesh, Native, None as Plain};
        use ClientAuth::{None as Anonymous, Optional, Required};

        let routable = addr("0.0.0.0:8443");
        let ip = addr("10.0.0.5:8443");
        let loopback = addr("127.0.0.1:8443");
        let loopback6 = addr("[::1]:8443");

        // `optional` is refused on every listener and in every mode.
        for mode in [Plain, Native, Mesh] {
            for bind in [routable, loopback, None] {
                let why = secure_profile_listener_violation(mode, bind, Some(Optional));
                assert!(why.unwrap().contains("optional"), "{mode} {bind:?}");
            }
        }
        // Loopback, UDS and named pipes are exempt from the rest.
        for mode in [Plain, Native, Mesh] {
            for bind in [loopback, loopback6, None] {
                for auth in [None, Some(Anonymous), Some(Required)] {
                    assert_eq!(
                        secure_profile_listener_violation(mode, bind, auth),
                        None,
                        "{mode} {bind:?} {auth:?}"
                    );
                }
            }
        }
        // `none`: no routable listener at all.
        for bind in [routable, ip] {
            for auth in [None, Some(Anonymous), Some(Required)] {
                let why = secure_profile_listener_violation(Plain, bind, auth).unwrap();
                assert!(why.contains("loopback"), "{why}");
            }
        }
        // `native`: a routable listener needs `required`.
        for auth in [None, Some(Anonymous)] {
            let why = secure_profile_listener_violation(Native, routable, auth).unwrap();
            assert!(why.contains("client_auth: required"), "{why}");
        }
        assert_eq!(
            secure_profile_listener_violation(Native, ip, Some(Required)),
            None
        );
        // `mesh`: nothing more.
        assert_eq!(
            secure_profile_listener_violation(Mesh, routable, None),
            None
        );
    }
}
