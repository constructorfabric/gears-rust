use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use secrecy::SecretString;
use toolkit_contract::runtime::tls::TlsRequirement;
use toolkit_security::tls::BetweenProcesses;

use super::*;

fn context(mode: BetweenProcesses) -> ClientTlsContext {
    ClientTlsContext::new(mode, BTreeMap::new(), None).unwrap()
}

/// A FIPS build: an unset `require_tls` defaults to `true`.
fn fips() -> bool {
    context(BetweenProcesses::None).requirement(None) == TlsRequirement::Required
}

/// A TCP listener on `127.0.0.1` that counts the connections it accepts.
async fn recording_listener() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (port, accepted)
}

fn credential() -> InternalAuthInterceptor {
    InternalAuthInterceptor::from_token(SecretString::from("platform-secret"))
}

/// Under `native`, a plaintext directory endpoint named by host is refused
/// while the client is built: no channel, no connection, so the platform
/// credential is never sent. `localhost` gets no exemption although it
/// resolves to the listener's loopback address.
#[tokio::test]
async fn native_refuses_a_plaintext_host_before_any_connection() {
    let (port, accepted) = recording_listener().await;
    let native = context(BetweenProcesses::Native);
    for endpoint in [
        format!("http://localhost:{port}"),
        format!("http://directory.gears.svc:{port}"),
    ] {
        let Err(err) = lazy_directory_client(&endpoint, &native, credential()) else {
            panic!("{endpoint} must be refused under native");
        };
        assert!(format!("{err:#}").contains("native"), "{endpoint}: {err:#}");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "nothing may be dialled");
}

/// A loopback IP literal and a UDS stay plaintext under `native`; the
/// loopback client really dials. In a FIPS build the default
/// requirement keeps them on TLS: refused before any connection.
#[tokio::test]
async fn native_allows_local_plaintext_endpoints() {
    use cf_system_sdks::directory::DirectoryClient as _;

    let fips = fips();
    let (port, accepted) = recording_listener().await;
    let native = context(BetweenProcesses::Native);
    let loopback = lazy_directory_client(
        &format!("http://127.0.0.1:{port}"),
        &native,
        InternalAuthInterceptor::disabled(),
    );
    match loopback {
        Ok(client) => {
            assert!(!fips, "a FIPS build must refuse plaintext to loopback");
            // The listener drops the connection, so the call fails, after
            // dialling.
            assert!(client.resolve_grpc_service("x.v1.Svc").await.is_err());
            assert!(
                accepted.load(Ordering::SeqCst) >= 1,
                "the loopback literal is dialled"
            );
        }
        Err(err) => {
            assert!(
                fips,
                "plaintext to a loopback literal under native: {err:#}"
            );
            assert!(format!("{err:#}").contains("FIPS"), "{err:#}");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(accepted.load(Ordering::SeqCst), 0, "nothing may be dialled");
        }
    }
    let uds = native.directory_connector("unix:///tmp/gears-hub.sock");
    assert_eq!(uds.is_err(), fips, "fips {fips}: {uds:?}");
    if let Ok(connector) = uds {
        assert!(connector.is_none(), "a UDS stays on tonic's own connector");
    }
    // No client connects to a named pipe: tonic would dial the URI over TCP.
    let pipe = native.directory_connector(r"pipe://\\.\pipe\gears-hub");
    assert!(pipe.is_err(), "{pipe:?}");
}

/// Outside `native`, a plaintext host is dialled as before, except in mode
/// `none` of a FIPS build: the directory client has no `require_tls` of its
/// own, so the FIPS default refuses plaintext, loopback included. `mesh`
/// always allows it.
#[tokio::test]
async fn other_modes_keep_plaintext_hosts() {
    let fips = fips();
    for endpoint in ["http://localhost:1", "http://127.0.0.1:1"] {
        let none = lazy_directory_client(endpoint, &context(BetweenProcesses::None), credential());
        match none {
            Ok(_) => assert!(!fips, "{endpoint}: a FIPS build must refuse plaintext"),
            Err(err) => assert!(
                fips && format!("{err:#}").contains("FIPS"),
                "{endpoint}, fips {fips}: {err:#}"
            ),
        }
        assert!(
            lazy_directory_client(endpoint, &context(BetweenProcesses::Mesh), credential()).is_ok(),
            "mesh, {endpoint}"
        );
    }
}

/// An `https` endpoint gets the TLS connector in every mode, also without a
/// client bundle (`WebPKI` roots).
#[tokio::test]
async fn https_uses_the_tls_connector() {
    drop(toolkit_security::tls::configured_provider().install_default());
    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Native,
        BetweenProcesses::Mesh,
    ] {
        let ctx = context(mode);
        assert!(
            ctx.directory_connector("https://directory.gears.svc:50051")
                .unwrap()
                .is_some(),
            "{mode}"
        );
        assert!(
            lazy_directory_client("https://directory.gears.svc:50051", &ctx, credential()).is_ok()
        );
    }
}
