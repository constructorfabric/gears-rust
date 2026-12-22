use std::collections::BTreeMap;
use std::sync::Arc;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use toolkit_security::tls::TlsBundleSpec;

use super::*;
use crate::runtime::config::ClientConfig;
use crate::wiring::{ClientTlsSettings, ClientTuning};

/// Bundles `internal` (with `ca`) and `public` (identity only, no `ca`).
struct Fixture {
    _dir: tempfile::TempDir,
    bundles: BTreeMap<String, Arc<TlsBundle>>,
}

fn fixture() -> Fixture {
    // Already installed is fine; FIPS builds refuse to build a TLS config
    // without one.
    drop(toolkit_security::tls::configured_provider().install_default());
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["worker".to_owned()])
        .unwrap()
        .signed_by(&key, &ca)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, content: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    };
    let ca_path = write("ca.crt", &ca.pem());
    let cert = write("tls.crt", &leaf.pem());
    let key = write("tls.key", &key.serialize_pem());
    let mut bundles = BTreeMap::new();
    bundles.insert(
        "internal".to_owned(),
        TlsBundle::load(
            "internal",
            TlsBundleSpec::new(Some(cert.clone()), Some(key.clone()), Some(ca_path)),
        )
        .unwrap(),
    );
    bundles.insert(
        "public".to_owned(),
        TlsBundle::load("public", TlsBundleSpec::new(Some(cert), Some(key), None)).unwrap(),
    );
    Fixture { _dir: dir, bundles }
}

fn context(f: &Fixture, mode: BetweenProcesses, default: Option<&str>) -> ClientTlsContext {
    ClientTlsContext::new(mode, f.bundles.clone(), default).unwrap()
}

fn tuning(bundle: Option<&str>, require_tls: Option<bool>) -> ClientTuning {
    ClientTuning {
        tls: bundle.map(|b| ClientTlsSettings {
            bundle: Some(b.to_owned()),
        }),
        require_tls,
        ..ClientTuning::default()
    }
}

#[test]
fn unknown_default_bundle_is_refused() {
    let f = fixture();
    let err = ClientTlsContext::new(BetweenProcesses::None, f.bundles, Some("nope")).unwrap_err();
    assert!(err.contains("tls.client.bundle"), "{err}");
}

#[test]
fn with_default_bundle_replaces_the_default_and_keeps_the_mode() {
    let f = fixture();
    let ctx = context(&f, BetweenProcesses::Native, Some("public"));
    let name = |ctx: &ClientTlsContext| ctx.default_bundle().map(|b| b.name().to_owned());

    let own = ctx.clone().with_default_bundle(Some("internal")).unwrap();
    assert_eq!(name(&own).as_deref(), Some("internal"));
    assert_eq!(own.mode(), BetweenProcesses::Native);
    let kept = ctx.clone().with_default_bundle(None).unwrap();
    assert_eq!(name(&kept).as_deref(), Some("public"));
    assert!(ctx.with_default_bundle(Some("nope")).is_err());
}

#[test]
fn per_client_bundle_overrides_the_default() {
    let f = fixture();
    let ctx = context(&f, BetweenProcesses::None, Some("public"));
    let cfg = tuning(Some("internal"), None)
        .with_client_tls(Some(ctx.clone()))
        .apply_to("https://billing:8443");
    assert_eq!(cfg.tls_bundle.as_ref().map(|b| b.name()), Some("internal"));
    let cfg = ClientTuning::default()
        .with_client_tls(Some(ctx))
        .apply_to("https://billing:8443");
    assert_eq!(cfg.tls_bundle.as_ref().map(|b| b.name()), Some("public"));
}

#[tokio::test]
async fn unknown_client_bundle_fails_the_build() {
    let f = fixture();
    let ctx = context(&f, BetweenProcesses::None, None);
    let t = tuning(Some("nope"), None).with_client_tls(Some(ctx));
    assert!(t.check_tls().unwrap_err().contains("`nope`"));
    let cfg = t.apply_to("https://billing:8443");
    assert!(cfg.tls_error().is_some());
    let err = crate::runtime::client::build_default_http_client("t", &cfg)
        .err()
        .unwrap();
    assert!(matches!(err, toolkit_http::HttpError::Tls(_)), "{err:?}");

    // Without process settings a named bundle fails the same way.
    let cfg = tuning(Some("internal"), None).apply_to("https://billing:8443");
    assert!(cfg.tls_error().is_some());
}

/// The `native` client checks: every inter-process client requires TLS,
/// has a bundle with `ca`; an explicit `require_tls: false` is refused.
#[test]
fn native_client_checks() {
    let f = fixture();
    let with_default = context(&f, BetweenProcesses::Native, Some("internal"));
    assert!(with_default.check_client(None, None).is_ok());
    assert!(with_default.check_client(None, Some(true)).is_ok());
    let err = with_default.check_client(None, Some(false)).unwrap_err();
    assert!(err.contains("require_tls: false"), "{err}");
    let err = with_default.check_client(Some("public"), None).unwrap_err();
    assert!(err.contains("has no `ca`"), "{err}");

    let no_default = context(&f, BetweenProcesses::Native, None);
    let err = no_default.check_client(None, None).unwrap_err();
    assert!(err.contains("needs a client bundle"), "{err}");
    assert!(no_default.check_client(Some("internal"), None).is_ok());

    // Other modes check the bundle name only.
    let none = context(&f, BetweenProcesses::None, None);
    assert!(none.check_client(None, Some(false)).is_ok());
    assert!(none.check_client(Some("public"), None).is_ok());
}

/// `native` requires TLS; plaintext to a loopback literal, a UDS or a named
/// pipe is exempt unless the FIPS-build default keeps loopback on TLS too.
#[tokio::test]
async fn native_requires_tls_with_the_local_exemption() {
    let f = fixture();
    let fips = crate::runtime::config::default_require_tls();
    let ctx = context(&f, BetweenProcesses::Native, Some("internal"));
    let t = ClientTuning::default().with_client_tls(Some(ctx));
    assert!(t.effective_require_tls());
    let cfg = t.apply_to("http://127.0.0.1:8080");
    assert!(cfg.require_tls);
    assert_eq!(cfg.allow_local_plaintext, !fips, "fips {fips}");
    assert_eq!(cfg.tls_scheme_violation().is_some(), fips, "fips {fips}");
    match crate::runtime::client::build_default_http_client("t", &cfg) {
        Ok(_) => assert!(!fips, "FIPS native must refuse plaintext to loopback"),
        Err(err) => assert!(
            fips && matches!(err, toolkit_http::HttpError::InvalidScheme { .. }),
            "plaintext to a loopback literal under native, fips {fips}: {err:?}"
        ),
    }

    for endpoint in [
        "http://localhost:8080",
        "http://orders.gears.svc:8080",
        "http://10.1.2.3:8080",
    ] {
        let cfg = t.apply_to(endpoint);
        let violation = cfg.tls_scheme_violation().expect(endpoint);
        let why = if fips { "require_tls" } else { "native" };
        assert!(violation.contains(why), "{violation}");
        let err = crate::runtime::client::build_default_http_client("t", &cfg)
            .err()
            .unwrap();
        assert!(
            matches!(err, toolkit_http::HttpError::InvalidScheme { .. }),
            "{endpoint}: {err:?}"
        );
    }
    for endpoint in ["unix:///run/gears.sock", "http://[::1]:1"] {
        assert_eq!(
            t.apply_to(endpoint).tls_scheme_violation().is_some(),
            fips,
            "{endpoint}, fips {fips}"
        );
    }
    assert!(
        t.apply_to("https://orders:8443")
            .tls_scheme_violation()
            .is_none()
    );
}

/// #6509: every mode × `require_tls` (unset, `true`, `false`) × endpoint
/// kind. The `native` local exemption never relaxes an explicit `true` or
/// the effective FIPS default; `native` still refuses an explicit `false`;
/// `none` and `mesh` keep their semantics.
#[test]
fn local_exemption_never_relaxes_an_independent_requirement() {
    let f = fixture();
    let fips = crate::runtime::config::default_require_tls();
    let local = [
        "http://127.0.0.1:8080",
        "http://127.10.0.1:8080",
        "http://[::1]:8080",
        "unix:///run/gears.sock",
    ];
    let remote = ["http://localhost:8080", "http://10.1.2.3:8080"];
    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Native,
        BetweenProcesses::Mesh,
    ] {
        let ctx = context(&f, mode, Some("internal"));
        for explicit in [None, Some(true), Some(false)] {
            let case = format!("{mode:?}, require_tls {explicit:?}, fips {fips}");
            // `mesh` ignores the build default.
            let required = explicit.unwrap_or(fips && mode != BetweenProcesses::Mesh);
            let expected = match mode {
                _ if required => TlsRequirement::Required,
                BetweenProcesses::Native => TlsRequirement::RequiredExceptLocal,
                BetweenProcesses::Mesh | BetweenProcesses::None => TlsRequirement::Optional,
            };
            assert_eq!(ctx.requirement(explicit), expected, "{case}");

            let refused = ctx.check_client(None, explicit);
            if mode == BetweenProcesses::Native && explicit == Some(false) {
                assert!(
                    refused.unwrap_err().contains("require_tls: false"),
                    "{case}"
                );
            } else {
                assert!(refused.is_ok(), "{case}: {refused:?}");
            }

            let t = tuning(None, explicit).with_client_tls(Some(ctx.clone()));
            assert_eq!(
                t.allows_local_plaintext(),
                expected == TlsRequirement::RequiredExceptLocal,
                "{case}"
            );
            assert!(
                t.apply_to("https://orders:8443")
                    .tls_scheme_violation()
                    .is_none(),
                "{case}"
            );
            for endpoint in local {
                let cfg = t.apply_to(endpoint);
                let refused = cfg.tls_scheme_violation().is_some();
                assert_eq!(
                    refused,
                    expected == TlsRequirement::Required,
                    "{case}, {endpoint}"
                );
            }
            for endpoint in remote {
                let refused = t.apply_to(endpoint).tls_scheme_violation().is_some();
                assert_eq!(
                    refused,
                    expected != TlsRequirement::Optional,
                    "{case}, {endpoint}"
                );
            }
        }
        if mode == BetweenProcesses::Native {
            let transport = native_transport(&ctx.requirement(None));
            let want = if fips {
                toolkit_http::TransportSecurity::TlsOnly
            } else {
                toolkit_http::TransportSecurity::TlsOnlyExceptLoopback
            };
            assert_eq!(transport, want, "process-level native client, fips {fips}");
        }
    }
}

/// An explicit `require_tls: true` under `native` refuses plaintext to a
/// loopback literal when the client is built, not only in the scheme check.
#[tokio::test]
async fn native_explicit_require_tls_refuses_loopback_at_build() {
    let f = fixture();
    let ctx = context(&f, BetweenProcesses::Native, Some("internal"));
    let cfg = tuning(None, Some(true))
        .with_client_tls(Some(ctx))
        .apply_to("http://127.0.0.1:8080");
    assert!(cfg.require_tls && !cfg.allow_local_plaintext);
    let err = crate::runtime::client::build_default_http_client("t", &cfg)
        .err()
        .unwrap();
    assert!(
        matches!(err, toolkit_http::HttpError::InvalidScheme { .. }),
        "{err:?}"
    );
}

/// An explicit `require_tls: true` outside `native` keeps refusing every
/// plaintext endpoint, loopback literals included.
#[test]
fn explicit_require_tls_has_no_local_exemption() {
    let f = fixture();
    let ctx = context(&f, BetweenProcesses::None, None);
    let cfg = tuning(None, Some(true))
        .with_client_tls(Some(ctx))
        .apply_to("http://127.0.0.1:8080");
    assert!(cfg.require_tls && !cfg.allow_local_plaintext);
    assert!(cfg.tls_scheme_violation().is_some());
}

/// Under `mesh`, an unset `require_tls` is `false` in every build (FIPS
/// included); an explicit `true` stays.
#[test]
fn mesh_drops_the_require_tls_default() {
    drop(toolkit_security::tls::configured_provider().install_default());
    let ctx = ClientTlsContext::new(BetweenProcesses::Mesh, BTreeMap::new(), None).unwrap();
    assert_eq!(ctx.requirement(None), TlsRequirement::Optional);
    assert_eq!(ctx.requirement(Some(true)), TlsRequirement::Required);
    let t = ClientTuning::default().with_client_tls(Some(ctx));
    assert!(!t.effective_require_tls());
    assert!(!t.apply_to("http://orders:8080").require_tls);
}

/// A client that requires TLS by default (the `AuthN` REST client) accepts
/// plaintext only for an explicit `require_tls: false`, which `native` refuses
/// at start-up. An unset key is not an opt-out in any mode, with or without
/// process settings, and the local exemption of `native` does not apply.
#[test]
fn only_an_explicit_false_opts_out_of_a_stricter_tls_default() {
    let f = fixture();
    let local = [
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
        "unix:///run/gears.sock",
    ];
    let remote = ["http://localhost:8080", "http://authn:8080"];
    for mode in [
        None,
        Some(BetweenProcesses::None),
        Some(BetweenProcesses::Mesh),
        Some(BetweenProcesses::Native),
    ] {
        let ctx = mode.map(|mode| context(&f, mode, Some("internal")));
        let native = mode == Some(BetweenProcesses::Native);
        for explicit in [None, Some(true), Some(false)] {
            let case = format!("{mode:?}, require_tls {explicit:?}");
            let t = tuning(None, explicit).with_client_tls(ctx.clone());
            assert_eq!(
                t.check_tls().is_err(),
                native && explicit == Some(false),
                "{case}"
            );
            let opted_out = !native && explicit == Some(false);
            for endpoint in local.into_iter().chain(remote) {
                let cfg = t.apply_to(endpoint).with_tls_required_by_default();
                assert_eq!(cfg.require_tls, !opted_out, "{case}, {endpoint}");
                assert_eq!(
                    cfg.tls_scheme_violation().is_some(),
                    !opted_out,
                    "{case}, {endpoint}"
                );
                assert_eq!(
                    cfg.check_tls_scheme().is_err(),
                    !opted_out,
                    "{case}, {endpoint}"
                );
            }
            let cfg = t
                .apply_to("https://authn:8443")
                .with_tls_required_by_default();
            assert!(cfg.check_tls_scheme().is_ok(), "{case}");
        }
    }
}

/// The client's own default holds whichever setter runs last; a client without
/// one keeps the local exemption.
#[test]
fn a_stricter_tls_default_does_not_depend_on_the_setter_order() {
    let url = "http://127.0.0.1:8080";
    let first = ClientConfig::new(url)
        .with_tls_required_by_default()
        .with_resolved_require_tls(true, None)
        .with_local_plaintext(true);
    let last = ClientConfig::new(url)
        .with_resolved_require_tls(true, None)
        .with_local_plaintext(true)
        .with_tls_required_by_default();
    let mesh = ClientConfig::new(url)
        .with_tls_required_by_default()
        .with_resolved_require_tls(false, None);
    for cfg in [first, last, mesh] {
        assert!(cfg.require_tls && !cfg.allow_local_plaintext);
        assert!(cfg.tls_scheme_violation().is_some());
    }

    let ordinary = ClientConfig::new(url)
        .with_resolved_require_tls(true, None)
        .with_local_plaintext(true);
    assert!(ordinary.tls_scheme_violation().is_none());

    let opted_out = ClientConfig::new(url)
        .with_tls_required_by_default()
        .with_resolved_require_tls(false, Some(false));
    assert!(!opted_out.require_tls);
    let back = opted_out.with_local_plaintext(true).with_require_tls(true);
    assert!(back.tls_scheme_violation().is_some());
}

/// The same rule in the HTTP client the transport builds.
#[tokio::test]
async fn native_refuses_loopback_plaintext_for_a_stricter_tls_default() {
    let f = fixture();
    let ctx = context(&f, BetweenProcesses::Native, Some("internal"));
    let cfg = ClientTuning::default()
        .with_client_tls(Some(ctx))
        .apply_to("http://127.0.0.1:8080")
        .with_tls_required_by_default();
    let err = crate::runtime::client::build_default_http_client("t", &cfg)
        .err()
        .unwrap();
    assert!(
        matches!(err, toolkit_http::HttpError::InvalidScheme { .. }),
        "{err:?}"
    );
}

#[test]
fn none_keeps_the_build_default() {
    drop(toolkit_security::tls::configured_provider().install_default());
    let ctx = ClientTlsContext::default();
    assert_eq!(
        ctx.requirement(None) == TlsRequirement::Required,
        crate::runtime::config::default_require_tls()
    );
    assert_eq!(ctx.requirement(Some(false)), TlsRequirement::Optional);
}

#[tokio::test]
async fn configure_http_client_builds_in_every_mode() {
    let f = fixture();
    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Native,
        BetweenProcesses::Mesh,
    ] {
        let ctx = context(&f, mode, Some("internal"));
        ctx.configure_http_client(toolkit_http::HttpClientBuilder::new())
            .build()
            .unwrap();
    }
}

#[test]
fn tls_is_a_known_tuning_key_and_rejects_unknown_subkeys() {
    assert!(ClientTuning::KEYS.contains(&"tls"));
    let t: ClientTuning =
        serde_json::from_value(serde_json::json!({ "tls": { "bundle": "internal" } })).unwrap();
    assert_eq!(t.tls_bundle_name(), Some("internal"));
    // gRPC clients apply `tls` too (TLS-3).
    assert!(!t.grpc_ignored_knobs().contains(&"tls"));
    assert!(
        serde_json::from_value::<ClientTuning>(serde_json::json!({ "tls": { "bundel": "x" } }))
            .is_err()
    );
}

/// The directory client's connector (TLS-3): `https` gets the default
/// bundle in every mode. Plaintext follows [`ClientTlsContext::requirement`]
/// of an unset `require_tls`: under `native` only a loopback IP literal, a
/// UDS or a named pipe, and none of them in a FIPS build; under `none` every
/// endpoint, and none in a FIPS build; under `mesh` every endpoint.
#[tokio::test]
async fn directory_connector_follows_the_mode() {
    let f = fixture();
    let fips = crate::runtime::config::default_require_tls();
    let local = [
        "http://127.0.0.1:50051",
        "http://[::1]:50051",
        "unix:///run/gears/hub.sock",
    ];
    let remote = ["http://localhost:50051", "http://directory.gears.svc:50051"];
    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Native,
        BetweenProcesses::Mesh,
    ] {
        let case = format!("{mode}, fips {fips}");
        let ctx = context(&f, mode, Some("internal"));
        assert!(
            ctx.directory_connector("https://directory.gears.svc:50051")
                .unwrap()
                .is_some(),
            "{case}"
        );
        let (local_refused, remote_refused) = match mode {
            BetweenProcesses::Native => (fips, true),
            BetweenProcesses::None => (fips, fips),
            BetweenProcesses::Mesh => (false, false),
        };
        for (endpoints, refused) in [(&local[..], local_refused), (&remote[..], remote_refused)] {
            for endpoint in endpoints {
                match ctx.directory_connector(endpoint) {
                    Ok(connector) => {
                        assert!(!refused, "{case}, {endpoint} must be refused");
                        assert!(connector.is_none(), "{case}, {endpoint}");
                    }
                    Err(err) => {
                        assert!(refused, "{case}, {endpoint}: {err}");
                        assert!(err.contains("https"), "{case}, {endpoint}: {err}");
                    }
                }
            }
        }
    }
}

/// #6523: the process-level gRPC connector follows the effective `native`
/// requirement, so a FIPS build gives loopback no plaintext exemption. In
/// `none` it leaves plaintext to the caller's own `require_tls` (the cluster
/// client's explicit `false` holds in a FIPS build); `mesh` allows it.
#[tokio::test]
async fn process_grpc_connector_follows_the_native_requirement() {
    let f = fixture();
    let fips = crate::runtime::config::default_require_tls();
    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Native,
        BetweenProcesses::Mesh,
    ] {
        let case = format!("{mode}, fips {fips}");
        let ctx = context(&f, mode, Some("internal"));
        assert!(
            ctx.process_grpc_connector("cluster", "https://cluster.gears.svc:50051")
                .unwrap()
                .is_some(),
            "{case}"
        );
        let loopback = ctx.process_grpc_connector("cluster", "http://127.0.0.1:50051");
        let host = ctx.process_grpc_connector("cluster", "http://localhost:50051");
        if mode == BetweenProcesses::Native {
            assert_eq!(loopback.is_err(), fips, "{case}: {loopback:?}");
            if let Err(err) = loopback {
                assert!(err.contains("FIPS") && err.contains("cluster"), "{err}");
            }
            assert!(host.unwrap_err().contains("native"), "{case}");
        } else {
            assert!(loopback.unwrap().is_none(), "{case}");
            assert!(host.unwrap().is_none(), "{case}");
        }
    }
}

/// A gRPC client applies the TLS bundle of its tuning (TLS-3): `apply_to`
/// puts it on the config, and `lazy_channel` builds an `https` channel with
/// it while a plaintext host is refused under `native`, and a loopback
/// literal too in a FIPS build.
#[cfg(feature = "grpc-client")]
#[tokio::test]
async fn grpc_client_applies_the_bundle_and_the_mode() {
    let f = fixture();
    let fips = crate::runtime::config::default_require_tls();
    let native = context(&f, BetweenProcesses::Native, Some("internal"));
    let tuning = ClientTuning::default().with_client_tls(Some(native));
    let https = tuning.apply_to("https://orders.gears.svc:50051");
    assert_eq!(
        https.tls_bundle.as_ref().map(|b| b.name()),
        Some("internal")
    );
    assert!(crate::grpc::lazy_channel(&https).is_ok());
    let err = crate::grpc::lazy_channel(&tuning.apply_to("http://localhost:50051"))
        .unwrap_err()
        .to_string();
    let why = if fips { "require_tls" } else { "native" };
    assert!(err.contains(why), "{err}");
    let loopback = crate::grpc::lazy_channel(&tuning.apply_to("http://127.0.0.1:50051"));
    assert_eq!(loopback.is_err(), fips, "fips {fips}: {loopback:?}");
}
