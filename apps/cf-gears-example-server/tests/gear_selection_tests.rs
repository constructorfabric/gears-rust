//! `gears.<name>.enabled` in the example server binary, over its real gears.
//!
//! Only for builds without the features below (or one that enables them): the gears they
//! link need settings `config/no-db.yaml` lacks, or list types-registry, which a test here
//! disables, in their `deps`.
#![cfg(not(any(
    feature = "account-management",
    feature = "bss-approvals",
    feature = "bss-ledger",
    feature = "bss-orders",
    feature = "bss-products",
    feature = "bss-rate-provider",
    feature = "chat-engine",
    feature = "credstore",
    feature = "file-parser",
    feature = "file-storage",
    feature = "graph-storage",
    feature = "mini-chat",
    feature = "model-registry",
    feature = "nodes-registry",
    feature = "oagw",
    feature = "oop-example",
    feature = "policy-engine",
    feature = "quota-resolver",
    feature = "resource-group",
    feature = "simple-user-settings",
    feature = "single-tenant",
    feature = "static-authn",
    feature = "static-authz",
    feature = "static-idp",
    feature = "static-license",
    feature = "static-tenants",
    feature = "tenant-resolver-rg",
    feature = "tr-authz",
    feature = "usage-collector",
    feature = "users-info-example",
)))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

fn cf_gears_binary() -> String {
    std::env::var("CARGO_BIN_EXE_cf-gears-example-server")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_CF_GEARS_EXAMPLE_SERVER"))
        .expect("CARGO_BIN_EXE_cf-gears-example-server must be set for tests")
}

/// The binary over `config/no-db.yaml` with `env`, its data under `home`.
fn command(home: &Path, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(cf_gears_binary());
    command
        .env("APP__SERVER__HOME_DIR", home)
        .envs(env.iter().copied())
        .arg("--config")
        .arg("../../config/no-db.yaml");
    command
}

/// `GET path`; the status line and body, or `None` while nothing answers.
fn get(addr: SocketAddr, path: &str) -> Option<(String, String)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    let (head, body) = response.split_once("\r\n\r\n")?;
    Some((head.lines().next()?.to_owned(), body.to_owned()))
}

/// Stops the server when a test ends, also by a panic.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

/// The gear catalog a server started with `env` answers with, and the status line of its
/// types registry for [`SDK_TYPE`].
fn catalog(env: &[(&str, &str)]) -> (String, String) {
    let home = tempfile::tempdir().expect("temporary data root");
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let bind = addr.to_string();
    let mut env = env.to_vec();
    env.push(("APP__GEARS__API_GATEWAY__CONFIG__BIND_ADDR", &bind));
    // api-gateway links the hub, whose default port may be taken.
    env.push(("APP__GEARS__GRPC_HUB__CONFIG__LISTEN_ADDR", "127.0.0.1:0"));
    let log_path = home.path().join("output.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut server = Server(
        command(home.path(), &env)
            .arg("run")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("start the server"),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some((status, body)) = get(addr, "/service-discovery/v1/gears")
            && status.contains(" 200 ")
        {
            let path = format!("/types-registry/v1/entities/{SDK_TYPE}");
            return (body, get(addr, &path).expect("the registry answers").0);
        }
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "the server exited before serving: {}",
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        assert!(Instant::now() < deadline, "the server did not answer");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A type of `license_resolver_sdk`, which license-resolver publishes.
const SDK_TYPE: &str = "gts.cf.core.lic.subj.v1~";

/// The types of the disabled gear's SDK stay: other gears derive from them.
#[test]
fn the_server_runs_without_a_gear_the_configuration_disables() {
    let gear = "\"license-resolver\"";
    let (all, sdk_type) = catalog(&[]);
    assert!(all.contains(gear), "{all}");
    assert!(sdk_type.contains(" 200 "), "{sdk_type}");
    let (selected, sdk_type) = catalog(&[("APP__GEARS__LICENSE_RESOLVER__ENABLED", "false")]);
    assert!(
        !selected.contains(gear) && selected.contains("\"tenant-resolver\""),
        "{selected}"
    );
    assert!(sdk_type.contains(" 200 "), "{sdk_type}");
}

#[test]
fn disabling_a_gear_the_gateway_requires_stops_the_boot_naming_both() {
    let home = tempfile::tempdir().expect("temporary data root");
    for mode in ["run", "migrate"] {
        let output = command(home.path(), &[("APP__GEARS__GRPC_HUB__ENABLED", "false")])
            .arg(mode)
            .output()
            .expect("run the server");
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{mode}: {log}");
        assert!(
            log.contains("gear 'api-gateway' requires gear 'grpc-hub', which is disabled"),
            "{mode}: {log}"
        );
    }
}

#[test]
fn migrate_creates_no_database_of_a_disabled_gear() {
    for (enabled, exists) in [("true", true), ("false", false)] {
        let home = tempfile::tempdir().expect("temporary data root");
        let database = home.path().join("selected.db");
        let dsn = format!("sqlite://{}?mode=rwc", database.display());
        let output = command(
            home.path(),
            &[
                ("APP__GEARS__TYPES_REGISTRY__ENABLED", enabled),
                ("APP__GEARS__TYPES_REGISTRY__DATABASE__DSN", &dsn),
            ],
        )
        .arg("migrate")
        .output()
        .expect("run the migrations");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(database.exists(), exists, "enabled: {enabled}");
    }
}
