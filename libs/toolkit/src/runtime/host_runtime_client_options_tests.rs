//! The `options` of `clients.consumes.<dep>` on their way through proxy
//! wiring (#6106): to the wire fn for either binding, and a warning for a block
//! no client reads.

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit_contract::wiring::ClientTuning;
use uuid::Uuid;

use super::{DbOptions, HostRuntime};
use crate::client_hub::ClientHub;
use crate::config::ConfigProvider;
use crate::context::GearCtx;
use crate::contracts::Gear;
use crate::discovery::{
    Binding, ClientEntry, ClientOptionsBlock, ConsumerRegistration, EndpointResolver, WireOutcome,
};
use crate::gts_publication::{GtsPublicationCapability, GtsPublicationDescriptor};
use crate::registry::RegistryBuilder;

struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

/// The consumed contract; `provider` registers it locally.
struct Widget;

/// The dependency, the binding and the options one wire fn saw.
type Seen = (&'static str, Binding, Option<Value>);

/// What the wire fns saw, kept in the runtime's hub: tests run in parallel.
#[derive(Default)]
struct Wired(Mutex<Vec<Seen>>);

struct Consumer;
#[async_trait::async_trait]
impl Gear for Consumer {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Provider;
#[async_trait::async_trait]
impl Gear for Provider {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        ctx.client_hub().register::<Widget>(Arc::new(Widget));
        Ok(())
    }
}

/// As a generated wire fn whose client reads its options.
fn wire(hub: &ClientHub, dep: &'static str) -> anyhow::Result<WireOutcome> {
    let entry = ClientEntry::new(hub, "consumer", dep, "Widget");
    let options = entry.options::<Widget>(hub);
    assert_eq!(
        options.config_path(),
        format!("gears.consumer.clients.consumes.{dep}")
    );
    let binding = options.binding();
    let value = options.value().cloned();
    hub.get::<Wired>()?.0.lock().push((dep, binding, value));
    Ok(match binding {
        Binding::Local => WireOutcome::Local,
        _ => WireOutcome::Remote,
    })
}

fn wire_provider(
    hub: &ClientHub,
    _resolver: Arc<dyn EndpointResolver>,
    _tuning: ClientTuning,
) -> anyhow::Result<WireOutcome> {
    wire(hub, "provider")
}

fn wire_remote(
    hub: &ClientHub,
    _resolver: Arc<dyn EndpointResolver>,
    _tuning: ClientTuning,
) -> anyhow::Result<WireOutcome> {
    wire(hub, "remote")
}

/// A client without options: a hand-written wire fn, or a generated one.
#[allow(
    clippy::unnecessary_wraps,
    clippy::needless_pass_by_value,
    reason = "must match the WireFn signature"
)]
fn wire_plain(
    _hub: &ClientHub,
    _resolver: Arc<dyn EndpointResolver>,
    _tuning: ClientTuning,
) -> anyhow::Result<WireOutcome> {
    Ok(WireOutcome::Remote)
}

static OF_PROVIDER: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "consumer",
    dep_gear: "provider",
    wire: wire_provider,
};
static OF_REMOTE: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "consumer",
    dep_gear: "remote",
    wire: wire_remote,
};
static PLAIN_OF_REMOTE: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "consumer",
    dep_gear: "remote",
    wire: wire_plain,
};
static SDK_OF_REMOTE: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "some-sdk",
    dep_gear: "remote",
    wire: wire_plain,
};

/// Start `consumer`, and `provider` when `co_located`, up to the end of the
/// startup, then stop. What the wire fns saw.
async fn start(
    co_located: bool,
    regs: Vec<&'static ConsumerRegistration>,
    config: Value,
) -> anyhow::Result<Vec<Seen>> {
    let mut builder = RegistryBuilder::default();
    builder.register_core_with_meta("consumer", &[], Arc::new(Consumer) as Arc<dyn Gear>);
    if co_located {
        builder.register_core_with_meta("provider", &[], Arc::new(Provider) as Arc<dyn Gear>);
    }
    start_registered(builder, regs, config).await
}

/// [`start`] for the gears in `builder`.
async fn start_registered(
    builder: RegistryBuilder,
    regs: Vec<&'static ConsumerRegistration>,
    config: Value,
) -> anyhow::Result<Vec<Seen>> {
    let hub = Arc::new(ClientHub::new());
    hub.register::<Wired>(Arc::default());
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        builder.build_topo_sorted().unwrap(),
        Arc::new(Config(config)),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    )
    .with_consumer_registrations(regs);
    let deps = Arc::clone(&runtime.dep_checker);
    let started = async {
        while deps
            .unresolved_deps()
            .contains(&crate::runtime::PREPARATION_GATE.to_owned())
        {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        cancel.cancel();
        std::future::pending::<()>().await;
    };
    // In this task: a thread-local subscriber sees the startup's events.
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        runtime.run_gear_phases(),
    );
    tokio::select! {
        result = run => result.expect("the runtime starts and stops")?,
        () = started => unreachable!("pending after the cancellation"),
    }
    Ok(std::mem::take(&mut *hub.get::<Wired>().unwrap().0.lock()))
}

#[tokio::test]
async fn the_wire_fn_gets_the_options_for_either_binding() {
    let options = json!({ "cache": { "max_entries": 8 } });
    let config = json!({ "consumer": { "clients": {
        "defaults": { "timeout": "1s" },
        "consumes": {
            "provider": { "options": options },
            "remote": { "options": null },
        },
    } } });

    let wired = start(true, vec![&OF_PROVIDER, &OF_REMOTE], config)
        .await
        .unwrap();

    assert_eq!(
        wired,
        [
            ("provider", Binding::Local, Some(options)),
            // The provider's registration of the contract serves this one too.
            ("remote", Binding::Local, None),
        ]
    );

    let options = json!({ "cache": {} });
    let config = json!({ "consumer": { "clients": { "consumes": {
        "remote": { "options": options }
    } } } });
    let wired = start(false, vec![&OF_REMOTE], config).await.unwrap();
    assert_eq!(wired, [("remote", Binding::Remote, Some(options))]);
}

/// Collects formatted log lines.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The warnings logged on this thread until the guard is dropped.
fn capture() -> (Captured, tracing::subscriber::DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    crate::test_tracing::keep_interest_shared();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish(),
    );
    (captured, guard)
}

impl Captured {
    fn unread(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("not read by any client"))
            .map(ToOwned::to_owned)
            .collect()
    }
}

/// Warned about: a block for a dep the gear does not consume, one for a client
/// without options, one of an SDK-level owner. Not warned about: a block that
/// was read, by whichever client of the dep, and an empty one.
#[tokio::test]
async fn a_block_no_client_reads_is_warned_about_by_its_path() {
    let config = json!({
        "consumer": { "clients": { "consumes": {
            "provider": { "options": { "secret-ish": "hunter2" } },
            "remote": { "options": { "secret-ish": "hunter2" } },
            "ghost": { "options": { "secret-ish": "hunter2" } },
            "quiet": { "options": { "cache": {} } },
        } } },
        "some-sdk": { "clients": { "consumes": {
            "remote": { "options": { "secret-ish": "hunter2" } },
        } } },
    });

    let (logs, guard) = capture();
    start(
        false,
        vec![&OF_PROVIDER, &PLAIN_OF_REMOTE, &SDK_OF_REMOTE],
        config.clone(),
    )
    .await
    .unwrap();
    drop(guard);
    let unread = logs.unread();
    assert_eq!(unread.len(), 3, "{unread:#?}");
    for path in [
        "gears.consumer.clients.consumes.remote.options",
        "gears.consumer.clients.consumes.ghost.options",
        "gears.some-sdk.clients.consumes.remote.options",
    ] {
        assert!(unread.iter().any(|line| line.contains(path)), "{unread:#?}");
    }
    let all = String::from_utf8(logs.0.lock().clone()).unwrap();
    assert!(!all.contains("hunter2"), "{all}");

    // One reading client of the dep is enough, in either order.
    for regs in [
        vec![&OF_REMOTE, &PLAIN_OF_REMOTE],
        vec![&PLAIN_OF_REMOTE, &OF_REMOTE],
    ] {
        let (logs, guard) = capture();
        start(false, regs, config.clone()).await.unwrap();
        drop(guard);
        let unread = logs.unread();
        assert!(
            !unread
                .iter()
                .any(|line| line.contains("gears.consumer.clients.consumes.remote.options")),
            "{unread:#?}"
        );
    }
}

/// A publisher with nothing to publish wires no registry client, so nothing
/// checks its options: startup succeeds and the warning says so. The same for a
/// value that is not even an object.
#[tokio::test]
async fn options_of_an_empty_publisher_are_reported_as_not_validated() {
    static EMPTY: GtsPublicationDescriptor = GtsPublicationDescriptor {
        gear: "publisher",
        publisher_version: "1.0.0",
        declarations: Vec::new,
        entities: None,
        backend: |_| anyhow::bail!("nothing to publish"),
        provider: "remote",
        wire: wire_remote,
    };
    struct Publisher;
    #[async_trait::async_trait]
    impl Gear for Publisher {
        async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
            Ok(())
        }
    }
    impl GtsPublicationCapability for Publisher {
        fn descriptor(&self) -> &'static GtsPublicationDescriptor {
            &EMPTY
        }
    }

    for options in [json!({ "secret-ish": "hunter2" }), json!("hunter2")] {
        let publisher = Arc::new(Publisher);
        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("publisher", &[], Arc::clone(&publisher) as Arc<dyn Gear>);
        builder.register_gts_publication_with_meta("publisher", publisher);
        let config = json!({ "publisher": { "clients": { "consumes": {
            "remote": { "options": options }
        } } } });

        let (logs, guard) = capture();
        let wired = start_registered(builder, Vec::new(), config).await.unwrap();
        drop(guard);

        assert_eq!(wired, [], "no registry client");
        let unread = logs.unread();
        assert_eq!(unread.len(), 1, "{unread:#?}");
        for part in [
            "gears.publisher.clients.consumes.remote.options",
            "neither validated nor applied",
        ] {
            assert!(unread[0].contains(part), "{unread:#?}");
        }
        let all = String::from_utf8(logs.0.lock().clone()).unwrap();
        assert!(!all.contains("hunter2"), "{all}");
    }
}

/// An owner that is no registered gear is known only from what it wires, here an
/// entry without options. Its other entry is reported all the same.
#[tokio::test]
async fn an_sdk_level_owner_without_options_is_checked_for_unread_ones() {
    let ghost = json!({ "options": { "secret-ish": "hunter2" } });
    for entries in [
        json!({ "ghost": ghost }),
        json!({ "remote": { "options": { "cache": {} } }, "ghost": ghost }),
    ] {
        let config = json!({ "some-sdk": { "clients": { "consumes": entries } } });
        let (logs, guard) = capture();
        start(false, vec![&SDK_OF_REMOTE], config).await.unwrap();
        drop(guard);

        let unread = logs.unread();
        assert_eq!(unread.len(), 1, "{unread:#?}");
        assert!(
            unread[0].contains("gears.some-sdk.clients.consumes.ghost.options"),
            "{unread:#?}"
        );
        let all = String::from_utf8(logs.0.lock().clone()).unwrap();
        assert!(!all.contains("hunter2"), "{all}");
    }
}

/// As a generated wire fn: a publication's (`reads`) validates the options and
/// reuses the gear's proxy; a client without options leaves them unread.
fn wire_proxy(hub: &ClientHub, dep: &'static str, reads: bool) -> WireOutcome {
    let entry = ClientEntry::new(hub, "consumer", dep, "Widget");
    if reads {
        assert!(entry.options::<Widget>(hub).value().is_some());
    }
    if hub.has_remote_proxy::<Widget>() {
        entry.reuses_proxy::<Widget>(hub);
    } else {
        hub.register_remote_proxy::<Widget>(Arc::new(Widget));
    }
    WireOutcome::Remote
}

/// The publication keeps the gear's proxy in a later batch, and warns once
/// unless that proxy was built from the options the publication has.
#[tokio::test]
async fn a_publication_reports_options_the_reused_proxy_was_built_without() {
    static PLAIN: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "consumer",
        dep_gear: "remote",
        wire: |hub, _, _| Ok(wire_proxy(hub, "remote", false)),
    };
    static WITH_OPTIONS: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "consumer",
        dep_gear: "remote",
        wire: |hub, _, _| Ok(wire_proxy(hub, "remote", true)),
    };
    static WITH_OTHER_OPTIONS: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "consumer",
        dep_gear: "other",
        wire: |hub, _, _| Ok(wire_proxy(hub, "other", true)),
    };
    static PUBLICATION: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "consumer",
        dep_gear: "remote",
        wire: |hub, _, _| Ok(wire_proxy(hub, "remote", true)),
    };

    for (consumer, warnings) in [(&PLAIN, 1), (&WITH_OPTIONS, 0), (&WITH_OTHER_OPTIONS, 1)] {
        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("consumer", &[], Arc::new(Consumer) as Arc<dyn Gear>);
        let hub = Arc::new(ClientHub::new());
        let runtime = HostRuntime::new(
            builder.build_topo_sorted().unwrap(),
            Arc::new(Config(json!({ "consumer": { "clients": { "consumes": {
                    "remote": { "options": { "secret-ish": "hunter2" } },
                    "other": { "options": { "secret-ish": "hunter3" } },
                } } } }))),
            DbOptions::None,
            Arc::clone(&hub),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        );
        let view = hub.for_gear("consumer");

        let (logs, guard) = capture();
        runtime.wire_consumer_registrations(&[consumer]).unwrap();
        let proxy = view.get::<Widget>().unwrap();
        runtime
            .wire_consumer_registrations(&[&PUBLICATION])
            .unwrap();
        runtime.warn_unread_client_options();
        drop(guard);

        assert!(Arc::ptr_eq(&proxy, &view.get::<Widget>().unwrap()));
        let logs = String::from_utf8(logs.0.lock().clone()).unwrap();
        let unapplied: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("valid but not applied to the publication"))
            .collect();
        assert_eq!(unapplied.len(), warnings, "{}: {logs}", consumer.dep_gear);
        let path = "gears.consumer.clients.consumes.remote.options";
        assert!(unapplied.iter().all(|line| line.contains(path)), "{logs}");
        // The publication read the block, so the end of the startup is silent on it.
        assert!(
            !logs
                .lines()
                .any(|line| line.contains("not read by any client") && line.contains(path)),
            "{logs}"
        );
        assert!(!logs.contains("hunter"), "{logs}");
    }
}

/// The process-wide proxy is shared between consumers, so a later consumer's
/// options are without effect there. In a gear's view, options nobody read are
/// left to the check at the end of the startup.
#[test]
fn a_reused_process_wide_proxy_warns_and_unread_options_of_a_gear_do_not() {
    let hub = ClientHub::new();
    let entry = |options: Value| {
        let view = hub.with_client_options(Some(ClientOptionsBlock::new(options)));
        ClientEntry::new(&view, "some-sdk", "remote", "Widget")
    };
    let (logs, guard) = capture();
    entry(json!({ "size": 1 })).reuses_proxy::<Widget>(&hub.for_gear("consumer"));
    entry(json!({ "cache": {} })).reuses_proxy::<Widget>(&hub);
    assert!(logs.0.lock().is_empty());
    entry(json!({ "size": 1 })).reuses_proxy::<Widget>(&hub);
    drop(guard);
    let logs = String::from_utf8(logs.0.lock().clone()).unwrap();
    assert!(logs.contains("the client options are ignored"), "{logs}");
    assert!(
        logs.contains("gears.some-sdk.clients.consumes.remote.options"),
        "{logs}"
    );
}
