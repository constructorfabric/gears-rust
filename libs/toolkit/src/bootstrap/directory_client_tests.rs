use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use secrecy::SecretString;
use toolkit_security::tls::BetweenProcesses;

use super::*;

fn context(mode: BetweenProcesses) -> ClientTlsContext {
    ClientTlsContext::new(mode, BTreeMap::new(), None).unwrap()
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

/// A loopback IP literal, a UDS and a named pipe stay plaintext under
/// `native`; the loopback client really dials.
#[tokio::test]
async fn native_allows_local_plaintext_endpoints() {
    use cf_system_sdks::directory::DirectoryClient as _;

    let (port, accepted) = recording_listener().await;
    let native = context(BetweenProcesses::Native);
    let client = lazy_directory_client(
        &format!("http://127.0.0.1:{port}"),
        &native,
        InternalAuthInterceptor::disabled(),
    )
    .unwrap();
    // The listener drops the connection, so the call fails, after dialling.
    assert!(client.resolve_grpc_service("x.v1.Svc").await.is_err());
    assert!(
        accepted.load(Ordering::SeqCst) >= 1,
        "the loopback literal is dialled"
    );
    for endpoint in ["unix:///tmp/gears-hub.sock", r"pipe://\\.\pipe\gears-hub"] {
        assert!(
            native.directory_connector(endpoint).unwrap().is_none(),
            "{endpoint} stays on tonic's own connector"
        );
    }
}

/// Outside `native`, a plaintext host is dialled as before.
#[tokio::test]
async fn other_modes_keep_plaintext_hosts() {
    for mode in [BetweenProcesses::None, BetweenProcesses::Mesh] {
        assert!(
            lazy_directory_client("http://localhost:1", &context(mode), credential()).is_ok(),
            "{mode}"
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
