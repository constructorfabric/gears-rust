use std::collections::BTreeMap;
use std::sync::Arc;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use toolkit_security::tls::TlsBundleSpec;

use super::*;
use crate::runtime::config::ClientConfig;
use crate::wiring::{ClientTlsSettings, ClientTuning};

/// Bundles `internal` (with `ca`) and `public` (identity only, no `ca`).
struct Fixture {
    dir: tempfile::TempDir,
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
    let leaf = CertificateParams::new(vec!["worker".to_owned(), "127.0.0.1".to_owned()])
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
    Fixture { dir, bundles }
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

/// `native` requires TLS; plaintext to a loopback literal or a UDS
/// is exempt unless the FIPS-build default keeps loopback on TLS too.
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

/// The start-up check of a static endpoint decides as the client does when it
/// is built, in every mode and build, and never repeats the endpoint.
#[tokio::test]
async fn the_static_endpoint_check_decides_as_a_client_with_its_own_tls_default() {
    let f = fixture();
    let none = context(&f, BetweenProcesses::None, Some("internal"));
    let contexts = [
        ("no settings", None),
        ("none", Some(none.clone())),
        ("none, secure profile", Some(none.with_secure_profile(true))),
        (
            "native",
            Some(context(&f, BetweenProcesses::Native, Some("internal"))),
        ),
        (
            "mesh",
            Some(context(&f, BetweenProcesses::Mesh, Some("internal"))),
        ),
    ];
    for (mode, ctx) in contexts {
        for explicit in [None, Some(true), Some(false)] {
            let t = tuning(None, explicit).with_client_tls(ctx.clone());
            let opted_out = mode != "native" && explicit == Some(false);
            let local_only = mode == "none, secure profile";
            for (endpoint, https, local) in [
                ("http://user:s3cret@127.0.0.1:8080", false, true),
                ("http://user:s3cret@[::1]:8080", false, true),
                ("http://user:s3cret@localhost:8080", false, false),
                ("http://user:s3cret@authn:8080", false, false),
                ("https://user:s3cret@127.0.0.1:8443", true, true),
                ("https://user:s3cret@authn:8443", true, false),
            ] {
                let case = format!("{mode}, require_tls {explicit:?}, {endpoint}");
                let checked = t.check_tls_required_endpoint(endpoint);
                let accepted = (https || opted_out) && (local || !local_only);
                assert_eq!(checked.is_ok(), accepted, "{case}: {checked:?}");

                let cfg = t.apply_to(endpoint).with_tls_required_by_default();
                let built = crate::runtime::client::build_default_http_client("t", &cfg);
                // Only the scheme decision: a FIPS build without a FIPS
                // provider refuses to build any TLS client.
                let refused = matches!(built, Err(toolkit_http::HttpError::InvalidScheme { .. }));
                assert_eq!(checked.is_err(), refused, "{case}");

                if let Err(message) = checked {
                    assert!(!message.contains("s3cret"), "{case}: {message}");
                    assert!(!message.contains("require_tls is"), "{case}: {message}");
                }
            }
        }
    }

    let unknown = tuning(Some("nope"), None).check_tls_required_endpoint("https://authn:8443");
    assert!(unknown.unwrap_err().contains("`nope`"));
}

/// A `require_tls: false` inherited from `clients.defaults` leaves the
/// requirement of a stricter client in force in every mode, and keeps its
/// meaning for an ordinary client: plaintext outside `native`, a start-up
/// error under it.
#[tokio::test]
async fn an_inherited_false_does_not_opt_out_of_a_stricter_tls_default() {
    let f = fixture();
    for mode in [
        None,
        Some(BetweenProcesses::None),
        Some(BetweenProcesses::Mesh),
        Some(BetweenProcesses::Native),
    ] {
        let ctx = mode.map(|mode| context(&f, mode, Some("internal")));
        let native = mode == Some(BetweenProcesses::Native);
        let inherited = ClientTuning {
            require_tls_inherited: true,
            ..tuning(None, Some(false))
        }
        .with_client_tls(ctx);
        assert_eq!(inherited.check_tls().is_err(), native, "{mode:?}");
        for endpoint in ["http://127.0.0.1:8080", "http://authn:8080"] {
            let ordinary = inherited.apply_to(endpoint);
            if !native {
                assert!(!ordinary.require_tls, "{mode:?}, {endpoint}");
                assert!(ordinary.check_tls_scheme().is_ok(), "{mode:?}, {endpoint}");
            }

            let strict = ordinary.with_tls_required_by_default();
            assert!(strict.require_tls, "{mode:?}, {endpoint}");
            assert!(!strict.allow_local_plaintext, "{mode:?}, {endpoint}");
            assert!(strict.check_tls_scheme().is_err(), "{mode:?}, {endpoint}");
            let err = crate::runtime::client::build_default_http_client("t", &strict)
                .err()
                .unwrap();
            assert!(
                matches!(err, toolkit_http::HttpError::InvalidScheme { .. }),
                "{mode:?}, {endpoint}: {err:?}"
            );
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

/// In every mode the client uses the default bundle: it reaches a server that
/// only the bundle's `ca` vouches for and that requires the bundle's
/// certificate. Without the bundle the same request fails.
#[tokio::test]
async fn configure_http_client_applies_the_default_bundle_in_every_mode() {
    use toolkit::runtime::{TlsListener, TlsListenerOptions, TlsMakeService};
    use toolkit_security::tls::{ClientAuth, ServerTls};

    let f = fixture();
    let server = ServerTls::new(
        Arc::clone(&f.bundles["internal"]),
        ClientAuth::Required,
        vec![b"http/1.1".to_vec()],
    )
    .unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/ping", tcp.local_addr().unwrap());
    let options = TlsListenerOptions::new("test");
    let listener = TlsListener::new(tcp, Arc::new(server), &options).unwrap();
    let router = axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
    tokio::spawn(async move { axum::serve(listener, TlsMakeService::new(router)).await });
    let get = async |ctx: &ClientTlsContext| {
        ctx.configure_http_client(toolkit_http::HttpClientBuilder::new().retry(None))
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .map(|response| response.status().as_u16())
    };

    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Native,
        BetweenProcesses::Mesh,
    ] {
        let with_bundle = get(&context(&f, mode, Some("internal"))).await;
        assert!(matches!(with_bundle, Ok(200)), "{mode}: {with_bundle:?}");
        let without = get(&context(&f, mode, None)).await;
        assert!(without.is_err(), "{mode}: {without:?}");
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
/// of an unset `require_tls`: under `native` only a loopback IP literal or a
/// UDS, and neither in a FIPS build; under `none` every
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

/// The secure installation profile (ADR-0013 "Secure installation profile"):
/// under `native` a client bundle also needs an identity; under `none` every
/// inter-process client may dial only a local endpoint, whatever its scheme,
/// and is refused when it is built (REST) or before its channel exists
/// (gRPC, directory).
#[tokio::test]
async fn the_secure_profile_tightens_the_client_rules() {
    let mut f = fixture();
    let trust = TlsBundle::load(
        "trust",
        TlsBundleSpec::new(None, None, Some(f.dir.path().join("ca.crt"))),
    )
    .unwrap();
    f.bundles.insert("trust".to_owned(), trust);

    let native = context(&f, BetweenProcesses::Native, Some("internal")).with_secure_profile(true);
    assert!(native.secure_profile());
    assert!(native.check_client(None, None).is_ok());
    let err = native.check_client(Some("trust"), None).unwrap_err();
    assert!(
        err.contains("has no `certificate` and `private_key`"),
        "{err}"
    );
    // Without the profile a trust-only bundle passes `native`.
    let plain_native = context(&f, BetweenProcesses::Native, Some("internal"));
    assert!(!plain_native.secure_profile());
    assert!(plain_native.check_client(Some("trust"), None).is_ok());
    // A FIPS build has no local exemption.
    let unset = if crate::runtime::config::default_require_tls() {
        TlsRequirement::Required
    } else {
        TlsRequirement::RequiredExceptLocal
    };
    assert_eq!(native.requirement(None), unset);

    let none = context(&f, BetweenProcesses::None, Some("internal")).with_secure_profile(true);
    assert!(none.local_only());
    assert_eq!(none.requirement(Some(false)), TlsRequirement::Optional);
    let mut t = ClientTuning::default().with_client_tls(Some(none.clone()));
    // Plaintext is opted in explicitly, so the FIPS build runs this too.
    t.require_tls = Some(false);
    assert!(t.local_only() && !t.allows_local_plaintext() && !t.effective_require_tls());
    for remote in ["https://billing.gears.svc:8443", "http://localhost:8080"] {
        let cfg = t.apply_to(remote);
        assert!(cfg.local_only);
        let err = crate::runtime::client::build_default_http_client("t", &cfg)
            .err()
            .unwrap();
        assert!(
            matches!(err, toolkit_http::HttpError::InvalidScheme { .. }),
            "{remote}: {err:?}"
        );
    }
    for local in ["http://127.0.0.1:8080", "https://127.0.0.1:8443"] {
        crate::runtime::client::build_default_http_client("t", &t.apply_to(local)).unwrap();
    }
    // The gRPC connectors: see `the_secure_profile_keeps_grpc_clients_local`.
    // The process-level REST client (edge proxy, spec fetcher) builds.
    none.configure_http_client(toolkit_http::HttpClientBuilder::new())
        .build()
        .unwrap();
}

/// #6527: under the secure profile with mode `none`, both gRPC connectors
/// (the shared private `grpc_connector`) refuse a non-local endpoint before
/// any scheme check, `https` included. A local endpoint then follows the
/// effective requirement: `https` always gets a connector; plaintext passes
/// `process_grpc_connector` (its caller applies its own `require_tls`) and
/// passes `directory_connector` only when the build default allows it (not
/// in a FIPS build).
#[tokio::test]
async fn the_secure_profile_keeps_grpc_clients_local() {
    let f = fixture();
    let fips = crate::runtime::config::default_require_tls();
    let none = context(&f, BetweenProcesses::None, Some("internal")).with_secure_profile(true);
    assert!(none.local_only());

    for remote in [
        "https://directory.gears.svc:50051",
        "https://localhost:50051",
        "http://localhost:50051",
        "http://10.1.2.3:50051",
    ] {
        let err = none.directory_connector(remote).unwrap_err();
        assert!(
            err.contains("tls.secure_profile") && err.contains("directory"),
            "{remote}: {err}"
        );
        let err = none.process_grpc_connector("cluster", remote).unwrap_err();
        assert!(
            err.contains("tls.secure_profile") && err.contains("cluster"),
            "{remote}: {err}"
        );
    }

    for local in ["https://127.0.0.1:50051", "https://[::1]:50051"] {
        assert!(
            none.directory_connector(local).unwrap().is_some(),
            "{local}"
        );
        assert!(
            none.process_grpc_connector("cluster", local)
                .unwrap()
                .is_some(),
            "{local}"
        );
    }

    for local in [
        "http://127.0.0.1:50051",
        "http://[::1]:50051",
        "unix:///run/gears/hub.sock",
    ] {
        assert!(
            none.process_grpc_connector("cluster", local)
                .unwrap()
                .is_none(),
            "{local}"
        );
        match none.directory_connector(local) {
            Ok(connector) => {
                assert!(!fips, "{local}: FIPS build must refuse plaintext");
                assert!(connector.is_none(), "{local}");
            }
            Err(err) => {
                assert!(fips, "{local}: {err}");
                assert!(
                    err.contains("FIPS") && err.contains("https"),
                    "{local}: {err}"
                );
            }
        }
    }

    // Without the profile `none` keeps no host rule for either connector.
    let open = context(&f, BetweenProcesses::None, Some("internal"));
    assert!(!open.local_only());
    assert!(
        open.directory_connector("https://directory.gears.svc:50051")
            .unwrap()
            .is_some()
    );
    assert!(
        open.process_grpc_connector("cluster", "http://localhost:50051")
            .unwrap()
            .is_none()
    );

    // The profile adds no host rule outside `none`.
    for mode in [BetweenProcesses::Native, BetweenProcesses::Mesh] {
        let ctx = context(&f, mode, Some("internal")).with_secure_profile(true);
        assert!(!ctx.local_only(), "{mode}");
        assert!(
            ctx.process_grpc_connector("cluster", "https://cluster.gears.svc:50051")
                .unwrap()
                .is_some(),
            "{mode}"
        );
    }
}

/// The secure profile with mode `none` restricts the hosts and never loosens
/// a client that requires TLS: an explicit `require_tls: true`, and the
/// TLS-only builder of the process-level clients (the FIPS-build default, set
/// explicitly here so every build runs it), keep refusing plaintext to
/// loopback.
#[tokio::test]
async fn the_secure_profile_never_loosens_a_tls_requirement() {
    let f = fixture();
    let none = context(&f, BetweenProcesses::None, Some("internal")).with_secure_profile(true);
    assert_eq!(none.requirement(Some(true)), TlsRequirement::Required);

    let mut t = ClientTuning::default().with_client_tls(Some(none.clone()));
    t.require_tls = Some(true);
    assert!(t.local_only() && t.effective_require_tls() && !t.allows_local_plaintext());
    let cfg = t.apply_to("http://127.0.0.1:8080");
    assert!(cfg.local_only && cfg.require_tls && !cfg.allow_local_plaintext);
    let err = crate::runtime::client::build_default_http_client("t", &cfg)
        .err()
        .unwrap();
    assert!(
        matches!(err, toolkit_http::HttpError::InvalidScheme { .. }),
        "{err:?}"
    );
    crate::runtime::client::build_default_http_client("t", &t.apply_to("https://127.0.0.1:8443"))
        .unwrap();

    // The edge proxy and spec fetcher: a TLS-only builder stays TLS-only.
    let client = none
        .configure_http_client(
            toolkit_http::HttpClientBuilder::new()
                .transport(toolkit_http::TransportSecurity::TlsOnly),
        )
        .build()
        .unwrap();
    for url in ["http://127.0.0.1:9/", "https://localhost:9/"] {
        let err = client.get(url).send().await.unwrap_err();
        assert!(
            matches!(err, toolkit_http::HttpError::InvalidScheme { .. }),
            "{url}: {err:?}"
        );
    }
}

/// A refused endpoint is named without its credentials, for REST and gRPC.
#[test]
fn a_scheme_refusal_shows_no_credentials() {
    let f = fixture();
    let native = context(&f, BetweenProcesses::Native, Some("internal"));
    let secure_none =
        context(&f, BetweenProcesses::None, Some("internal")).with_secure_profile(true);
    let endpoint = "http://user:s3cret@authn:8080/s3cret?token=s3cret#s3cret";
    for t in [
        tuning(None, Some(true)),
        ClientTuning::default().with_client_tls(Some(native)),
        tuning(None, Some(false)).with_client_tls(Some(secure_none)),
    ] {
        let cfg = t.apply_to(endpoint);
        for refusal in [
            cfg.tls_scheme_violation().unwrap(),
            cfg.check_tls_scheme().unwrap_err(),
            crate::runtime::client::build_default_http_client("t", &cfg)
                .err()
                .unwrap()
                .to_string(),
        ] {
            assert!(refusal.contains("http://authn:8080"), "{refusal}");
            assert!(!refusal.contains("s3cret"), "{refusal}");
        }
    }
}

/// The refusals of the gRPC connector name the endpoint without its
/// credentials, whichever requirement refuses it. Its callers (the directory
/// client, api-gateway, the cluster client) pass the message on.
#[tokio::test]
async fn a_grpc_refusal_shows_no_credentials() {
    let f = fixture();
    let endpoint = "http://user:s3cret@hub:50051/s3cret?token=s3cret#s3cret";
    for mode in [BetweenProcesses::Native, BetweenProcesses::None] {
        let ctx = context(&f, mode, Some("internal"));
        let mut refusals = vec![
            ctx.grpc_connector("directory", endpoint, &TlsRequirement::RequiredExceptLocal),
            ctx.grpc_connector("directory", endpoint, &TlsRequirement::Required),
        ];
        if mode == BetweenProcesses::Native {
            refusals.push(ctx.directory_connector(endpoint));
            refusals.push(ctx.process_grpc_connector("cluster", endpoint));
        } else {
            let secure = ctx.clone().with_secure_profile(true);
            refusals.push(secure.process_grpc_connector("cluster", endpoint));
        }
        for refusal in refusals {
            let refusal = refusal.unwrap_err();
            assert!(refusal.contains("endpoint http://hub:50051:"), "{refusal}");
            assert!(!refusal.contains("s3cret"), "{refusal}");
        }
    }
}

/// The local exemption of `native` covers only what tonic really opens as a
/// socket. tonic dials `npipe://`, `pipe://` and `UNIX://` over plain TCP, so
/// these are refused before a channel exists, with a loopback literal too. It
/// opens `unix://127.0.0.1:port` as a socket at a relative path: refused.
#[cfg(feature = "grpc-client")]
#[tokio::test]
async fn native_grpc_local_exemption_matches_what_tonic_dials() {
    let f = fixture();
    let ctx = context(&f, BetweenProcesses::Native, Some("internal"));
    let t = ClientTuning::default().with_client_tls(Some(ctx));
    assert!(crate::grpc::lazy_channel(&t.apply_to("http://localhost:1")).is_err());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    for scheme in ["npipe", "pipe", "UNIX"] {
        let uri = format!("{scheme}://localhost:{port}");

        // What tonic does with the URI when nothing refuses it.
        let endpoint = tonic::transport::Endpoint::from_shared(uri.clone()).unwrap();
        let dial = tokio::spawn(async move { endpoint.connect().await });
        tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
            .await
            .unwrap_or_else(|_| panic!("tonic did not dial {uri} over TCP"))
            .unwrap();
        dial.abort();

        for host in ["localhost", "127.0.0.1", "[::1]"] {
            let uri = format!("{scheme}://{host}:{port}");
            let refused = crate::grpc::lazy_channel(&t.apply_to(&uri));
            assert!(refused.is_err(), "{uri} is accepted and dialled over TCP");
        }
    }

    // Not the listener at this address, but a file in the working directory.
    #[cfg(unix)]
    {
        let endpoint =
            tonic::transport::Endpoint::from_shared(format!("unix://127.0.0.1:{port}")).unwrap();
        let err = endpoint.connect().await.expect_err("no such socket file");
        let err = format!("{err:?}");
        assert!(err.contains("NotFound"), "{err}");
    }
    for host in ["127.0.0.1", "[::1]"] {
        let uri = format!("unix://{host}:{port}");
        let refused = crate::grpc::lazy_channel(&t.apply_to(&uri));
        assert!(refused.is_err(), "{uri} is a relative socket path");
    }

    // The FIPS default refuses plaintext over a socket too.
    let fips = crate::runtime::config::default_require_tls();
    for uri in ["unix:/run/gears.sock", "unix:///run/gears.sock"] {
        let channel = crate::grpc::lazy_channel(&t.apply_to(uri));
        assert_eq!(channel.is_err(), fips, "{uri}");
    }
}
