# eventctl

## What eventctl is

eventctl is the Event Broker's command-line client. It reads topics and event
types, reads the types registry, publishes events, consumes with an ephemeral
group, validates bodies against their types, and manages contexts and the
principal's identity and token. It is safe to script: the exit codes are
listed below, the output is a table on a terminal and JSON on a pipe, and no
error line quotes a credential or an identity value.

## Quickstart

One walkthrough of the whole flow, on the stack the event-broker e2e suite
boots: set up a context, read the topics and types, publish, consume,
validate. The ports, ids and sequence numbers below are the ones of the boot
this section was captured on; every boot mints its own. The boot helper parks
in `signal.pause()`, so this walkthrough is Unix-only.

### Boot a broker

Build the three binaries the helper needs: `make e2e-event-broker-build`.
The boot helper runs under `.venv`, which `make py-env` creates; the build
target does not create it:

    make py-env
    make e2e-event-broker-build

Run the boot helper from the repo root. It starts flight control and the
broker (memory storage, the demo topic and event types), prints the exports
to paste into the terminal the CLI runs in, and holds the stack until Ctrl-C:

    E2E_BINARY=$PWD/target/eb-e2e/cf-gears-event-broker-server \
    E2E_FLIGHT_CONTROL_BINARY=$PWD/target/debug/test-flight-control \
    .venv/bin/python testing/e2e/suites/event_broker/demo_boot.py

    export EVENTCTL_BROKER="http://127.0.0.1:36653"
    export EVENTCTL_REGISTRY="http://127.0.0.1:34173"
    export EVENTCTL_TOKEN="eb-e2e-principal-a"
    export EVENTCTL_IDENTITY_SUBJECT="aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
    export EVENTCTL_IDENTITY_TENANT="00000000-0000-0000-0000-000000000002"

The helper also prints `export EVENTCTL=...`, the same binary as an absolute
path; paste it too, and set an isolated `HOME` and `XDG_CONFIG_HOME` yourself:

    export EVENTCTL="$PWD/target/debug/eventctl"
    export HOME=/tmp/eventctl-demo-home XDG_CONFIG_HOME=/tmp/eventctl-demo-home

The isolated `HOME` and `XDG_CONFIG_HOME` keep the demo off your own config
file; the rules are in `## Contexts and precedence`, below.

### A context holds the endpoints, the credential and the identity

    $EVENTCTL auth whoami
    {"subject":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","tenant":"00000000-0000-0000-0000-000000000002","source":{"kind":"context"},"verification":"read locally, not verified"}

    $EVENTCTL context set demo --broker "$EVENTCTL_BROKER" --auth static-bearer \
      --token-env EVENTCTL_TOKEN --identity-subject "$EVENTCTL_IDENTITY_SUBJECT" \
      --identity-tenant "$EVENTCTL_IDENTITY_TENANT"
    $EVENTCTL context use demo
    $EVENTCTL context show demo
    {"context":"demo","config":"/tmp/eventctl-demo-home/eventctl/config.yaml","broker":{"value":"http://127.0.0.1:36653/","from":"EVENTCTL_BROKER"},"credential":{"value":"env:EVENTCTL_TOKEN","from":"EVENTCTL_TOKEN"},"identity":{"value":{"subject":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","tenant":"00000000-0000-0000-0000-000000000002"},"from":"EVENTCTL_IDENTITY_SUBJECT and EVENTCTL_IDENTITY_TENANT"},"output":{"value":"json","from":"default"}}

The token never sits in the file: the context names the environment variable
it comes from (`## Contexts and precedence`). `set` and `use` wrote the
config file `show` names (they rewrite the whole file: `## The config file is
rewritten by set and use`, below):

    current-context: demo
    contexts:
      demo:
        broker: http://127.0.0.1:36653
        auth:
          kind: static-bearer
          token-env: EVENTCTL_TOKEN
        identity:
          subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
          tenant: 00000000-0000-0000-0000-000000000002

### What the broker serves

23 topics; the demo topic is the one this walkthrough uses:

    $EVENTCTL topic list | jq -r '.[].id'
    gts.cf.core.events.topic.v1~cf.core.demo.topic.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.bytes.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.drain.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.four_part.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.fresh.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.key_order.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.keyed.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.longpoll.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.ownership.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.prefilled.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.progress.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.retention.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.sel_exact.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.sel_family.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.sel_late.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.sel_nomatch.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.sel_prefix.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.sel_subject.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.slow_publish.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.stream.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.strict.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.subject_selector.v1
    gts.cf.core.events.topic.v1~cf.e2e.event_broker.subtree.v1

The demo topic serves two event types:

    $EVENTCTL type list --topic "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1" | jq -r '.[].id'
    gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~
    gts.cf.core.events.event.v1~cf.core.demo.spread.v1~

A registry read has no broker fallback; the setting resolves as below. The
record is long; a `jq` projection keeps the fields that matter:

    $EVENTCTL type describe "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~" --source registry \
      --registry "$EVENTCTL_REGISTRY" | jq '{type_id, lifecycle_status, traits: .effective_traits, own_schema: .resolved_schema.allOf[1]}'
    {
      "type_id": "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~",
      "lifecycle_status": "active",
      "traits": {
        "allowed_subject_types": [
          "gts.cf.core.demo.subject.v1~"
        ],
        "partition_key": "/subject_tenant",
        "topic": "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"
      },
      "own_schema": {
        "properties": {
          "data": {
            "type": [
              "object",
              "null"
            ]
          }
        },
        "type": "object"
      }
    }

### Publish one event

    $EVENTCTL produce --data @testing/e2e/suites/event_broker/fixtures/event.json
    {"id":"01a250e2-58e9-749e-89d7-b449e552c793","outcome":"accepted"}

### Publish a pipe of events

Without `--data`, `produce` reads one event body per stdin line and prints
one result line per event:

    printf '%s\n%s\n%s\n' \
      '{"type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","subject":"pipe-1","source":"quickstart","subject_type":"gts.cf.core.demo.subject.v1~","occurred_at":"2026-06-15T10:01:00Z","data":{"greeting":"pipe one"}}' \
      '{"type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","subject":"pipe-2","source":"quickstart","subject_type":"gts.cf.core.demo.subject.v1~","occurred_at":"2026-06-15T10:02:00Z","data":{"greeting":"pipe two"}}' \
      '{"type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","subject":"pipe-3","source":"quickstart","subject_type":"gts.cf.core.demo.subject.v1~","occurred_at":"2026-06-15T10:03:00Z","data":{"greeting":"pipe three"}}' \
      | $EVENTCTL produce --debug
    {"line":1,"id":"01a250e2-590e-741b-8684-dbc7e082f3ea","outcome":"accepted"}
    {"line":2,"id":"01a250e2-5918-70fb-8676-230f1e5ed808","outcome":"accepted"}
    {"line":3,"id":"01a250e2-5918-70fb-8676-2310e89fc4fa","outcome":"accepted"}

The same run logs the batch publish on stderr:

    eventctl debug: publish_batch 127.0.0.1:36653: ok in 41ms

What `--debug` logs and what it never logs: `## Why there is no wire-level
trace`. An interrupted pipe run prints the line to re-run from: `## Re-running
a pipe produce`.

### Consume

`consume` reads the events one ephemeral group reads. The default start
position is `end`, so a run only sees events published after it starts; start
before the produce to read the events stored above (`-n 2` stops after two
printed events, the idle timeout bounds the run):

    $EVENTCTL consume --type "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~" --from @-10m -n 2 --idle-timeout 5s
    {"id":"01a250e2-58e9-749e-89d7-b449e552c793","type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","subject_tenant":"00000000-0000-0000-0000-000000000002","source":"eventctl-e2e","subject":"quickstart-greeting","subject_type":"gts.cf.core.demo.subject.v1~","subject_owner":null,"occurred_at":"2026-06-15T10:00:00Z","trace_parent":null,"data":{"greeting":"hello from eventctl"},"partition":0,"sequence":1,"sequence_time":"2026-12-07T14:22:20.940061399Z","meta":null}
    {"id":"01a250e2-590e-741b-8684-dbc7e082f3ea","type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","subject_tenant":"00000000-0000-0000-0000-000000000002","source":"quickstart","subject":"pipe-1","subject_type":"gts.cf.core.demo.subject.v1~","subject_owner":null,"occurred_at":"2026-06-15T10:01:00Z","trace_parent":null,"data":{"greeting":"pipe one"},"partition":0,"sequence":2,"sequence_time":"2026-12-07T14:22:20.998064749Z","meta":null}

`--from start` reads the stored history whole; a `jq` projection keeps it
short:

    $EVENTCTL consume --type "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~" --from start -n 4 --idle-timeout 5s | jq -c '{id, subject, data, partition, sequence}'
    {"id":"01a250e2-58e9-749e-89d7-b449e552c793","subject":"quickstart-greeting","data":{"greeting":"hello from eventctl"},"partition":0,"sequence":1}
    {"id":"01a250e2-590e-741b-8684-dbc7e082f3ea","subject":"pipe-1","data":{"greeting":"pipe one"},"partition":0,"sequence":2}
    {"id":"01a250e2-5918-70fb-8676-230f1e5ed808","subject":"pipe-2","data":{"greeting":"pipe two"},"partition":0,"sequence":3}
    {"id":"01a250e2-5918-70fb-8676-2310e89fc4fa","subject":"pipe-3","data":{"greeting":"pipe three"},"partition":0,"sequence":4}

Start positions, scopes and the group's lifetime: `## Consuming`; the bounds
a CI run needs: `## Bounding a consume in CI`.

The demo topic's second event type partitions by the event's `id`, so the
events of one publish are spread across the topic's partitions:

    for i in 1 2 3 4 5 6; do printf '{"type":"gts.cf.core.events.event.v1~cf.core.demo.spread.v1~","subject":"spread-%s","source":"quickstart","subject_type":"gts.cf.core.demo.subject.v1~","occurred_at":"2026-06-15T10:04:00Z","data":{}}\n' "$i"; done | $EVENTCTL produce
    {"line":1,"id":"01a250e2-5aaf-74d1-9df8-be3461cf2edf","outcome":"accepted"}
    {"line":2,"id":"01a250e2-5abb-721e-bdf1-c4a1b923a67d","outcome":"accepted"}
    {"line":3,"id":"01a250e2-5abb-721e-bdf1-c4a241761fb0","outcome":"accepted"}
    {"line":4,"id":"01a250e2-5abb-721e-bdf1-c4a3353b0cd1","outcome":"accepted"}
    {"line":5,"id":"01a250e2-5abb-721e-bdf1-c4a46b972c2f","outcome":"accepted"}
    {"line":6,"id":"01a250e2-5abb-721e-bdf1-c4a52aa7168c","outcome":"accepted"}

    $EVENTCTL consume --type "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~" --from @-5m -n 6 --idle-timeout 5s | jq -c '{subject, partition, sequence}'
    {"subject":"spread-3","partition":1,"sequence":1}
    {"subject":"spread-6","partition":6,"sequence":1}
    {"subject":"spread-1","partition":2,"sequence":1}
    {"subject":"spread-5","partition":0,"sequence":5}
    {"subject":"spread-2","partition":1,"sequence":2}
    {"subject":"spread-4","partition":0,"sequence":6}

### Validate

`type validate` checks bodies the way `produce` checks them and publishes
nothing. A body whose `data` is not an object and a body of an unregistered
type both fail, and the run exits 7:

    printf '%s\n%s\n' \
      '{"type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","subject":"bad-data","source":"quickstart","subject_type":"gts.cf.core.demo.subject.v1~","occurred_at":"2026-06-15T10:05:00Z","data":"not-an-object"}' \
      '{"type":"gts.cf.core.events.event.v1~cf.e2e.eventctl.unregistered.v1~","subject":"u","source":"quickstart","subject_type":"gts.cf.core.demo.subject.v1~","occurred_at":"2026-06-15T10:06:00Z","data":{}}' \
      | $EVENTCTL type validate
    {"line":1,"valid":false,"pointer":"/data","keyword":"type"}
    {"line":2,"valid":false,"pointer":"","keyword":"unresolved_type"}
    {"error":{"category":"invalid_argument","status":null,"code":null,"detail":"the validation reported a failing event","resource_type":null,"resource_name":null}}

A valid body prints its row and exits 0:

    $EVENTCTL type validate --data @testing/e2e/suites/event_broker/fixtures/event.json
    {"line":1,"valid":true,"pointer":"","keyword":null}

Every code: `## Exit codes`.

Ctrl-C in the boot terminal stops the broker and flight control.

## The two event terms

An event with no `subject_owner` is a **tenant-wide** event: it is delivered
to the readers of its tenant that the PDP permits to consume it, and a reader
that asks only for its own events (`OnlyMine`) never receives it. An event
type is **user-scoped** when every event of it carries a `subject_owner`. The
broker enforces that only for a type whose partition key is `/subject_owner`
(an unowned event is refused with `400 PartitionKeyUnresolved`); for any
other type it is the producers' and the PDP's rule.

`produce`'s and `consume`'s `--scope user` produces and reads user-scoped
events, `--scope tenant` tenant-wide ones.

## Verbs

- `topic list` (alias `ls`) lists every topic.
- `topic describe TOPIC-ID` shows one topic and the event types declared on it.
- `type list` (alias `ls`) lists every event type. `--topic TOPIC-ID` keeps one
  topic's types. `--source` is `broker` (the default), `registry` or `both`;
  `both` marks each registry row with whether the broker serves the type to the
  caller. `--topic` with `registry` or `both` is refused with exit 2.
- `type describe TYPE-ID` shows one event type with its payload schema.
  `--source` is `broker` (the default) or `registry`.
- `context set NAME`, `context use NAME`, `context list` (alias `ls`) and
  `context show [NAME]` manage the config file's contexts, below.
- `auth whoami` reports the principal the run acts as, from the token and the
  context. `auth token` prints the access token the CLI sends.
- `produce --data JSON|@FILE` publishes one event built from the body. Without
  `--data` it reads stdin, one full event body per line, and publishes each
  event as it is read, printing one JSON result line per event. `--scope
  user|tenant` says whose event the body is: without the flag the body stands
  as given; `user` fills an absent `subject_owner` with the caller's subject;
  `tenant` refuses a body that carries one. The two event terms:
  `## The two event terms`, above. `--tenant UUID` fills an absent
  `subject_tenant` (else the identity's tenant). The broker resolves the topic
  from the event's type; the members `partition`, `sequence`, `sequence_time`
  and `meta` are refused.
- `consume --type TYPE-ID|--topic TOPIC-ID` reads the events one ephemeral
  group reads; `## Consuming`, below. `--type` and `--topic` are repeatable
  and may be combined. `--from start|end|@RFC3339|@-DURATION|P:N` sets where
  the run starts (repeatable; only `P:N` may repeat). `-n N` (`--count N`)
  stops after N printed events. `--idle-timeout DURATION` ends the run after
  that long without a printed event, at least 1s. `--scope user|tenant`
  (default `tenant`) and `--tenant UUID` set the reading scope of the two
  event terms.
- `type validate --data JSON|@FILE` checks one event body, or, without the
  flag, reads stdin, one body per line, against each event's type's schema the
  way `produce` checks it locally. Nothing is published. One row per event on
  stdout; the run exits 7 when any event fails.

The registry view's fields are the registry's own: `content`,
`resolved_schema` and `effective_traits` as the wire serves them, and the
registry rows' JSON is re-serialized with sorted key order, so a row's key
order is not the registry's.

A known gap: `## Gaps the CLI reports instead of faking`, below.

The global flags, usable before any subcommand:

- `--broker URL` and `--registry URL`, the two endpoints;
- `--config FILE`, the config file to read instead of the default one;
- `--context NAME`, the context to select;
- `-o table|json`, the output format;
- `--debug`, one stderr line per call the CLI itself issues, below.

## Contexts and precedence

The config file is a YAML document at `eventctl/config.yaml` in the user's
config dir, or the file `--config FILE` or `EVENTCTL_CONFIG` names. It holds
`current-context` (the name used when nothing else selects one) and `contexts`
(a map of names to settings). A config file larger than the 1 MiB cap is
refused before it is parsed, with exit 2: `cannot read the config file <path>
(from <source>): larger than the 1 MiB cap`. Each context can set:

- `broker`, the Event Broker's base URL;
- `registry`, the types registry's base URL, which only a `--source
  registry|both` read needs;
- `auth`, the credential: the kind (`static-bearer`) and where the token comes
  from, `token-env` or `token-file`; a `token-file` larger than the 1 MiB cap
  is refused with exit 3: `no credential: <source> is larger than the 1 MiB cap`;
- `identity`, the subject and tenant the run acts as, as ids or as the claim
  names to read the token's JWT payload with;
- `allow-insecure-http`, below;
- `tls`, the CA and client certificate the broker client uses, below.

One context is selected: `--context NAME`, else `EVENTCTL_CONTEXT`, else the
file's `current-context`. No context and no `--broker` is exit 2.

Each setting is read from the flag first, then from its environment variable,
then from the selected context, then from the default. The variable names, as
the code spells them: `EVENTCTL_BROKER`, `EVENTCTL_REGISTRY`, `EVENTCTL_CONFIG`,
`EVENTCTL_CONTEXT`, `EVENTCTL_TOKEN`, `EVENTCTL_IDENTITY_SUBJECT`,
`EVENTCTL_IDENTITY_TENANT`. A secret is never a value in the file or a flag:
the token comes from an environment variable or a file the context names.

## The config file is rewritten by `set` and `use`

`context set` and `context use` write the whole file back, so comments and the
key order of a hand-edited file are lost. The write goes through a temp file
and a rename, so two concurrent writers never leave a half-written file: the
last rename wins. A config file is a local file, written rarely by one person.
A write whose serialized file is larger than the 1 MiB cap is refused with
exit 2, `cannot write the config file <path> (from the context being saved):
larger than the 1 MiB cap`, and the previous file stands.

## `allow-insecure-http`

A credential is never sent over `http://` to a non-loopback host: the run ends
with exit 2 before any call, unless the selected context sets
`allow-insecure-http: true`. Loopback means a literal loopback IP
(`127.0.0.0/8`, `::1`) or the name `localhost`; no name is resolved, so any
other name is remote. The same key covers the registry endpoint, which
receives the caller's bearer too.

## `tls`

A broker that serves its API under a private CA, or that requires a client
certificate (`tls.between_processes: native` with `client_auth: required`,
see [ADR-0013](../../../../docs/arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md)),
is reached with a `tls` block in the context:

```yaml
contexts:
  prod:
    broker: https://event-broker.gears.svc:8443
    tls:
      ca: ca.crt                # PEM trust bundle; the WebPKI roots without it
      certificate: client.crt   # PEM client chain, leaf first
      private-key: client.key   # PEM key of the leaf
```

The block needs a `ca`, a `certificate` with its `private-key`, or both; half
an identity is exit 2. Relative paths are joined to the config file's
directory. The block applies to the broker whichever source names it
(`--broker`, `EVENTCTL_BROKER` or the context), and only to the broker: the
registry client keeps its own defaults.

With a `tls` block the broker URL must be `https`, loopback included: an
`http` URL is exit 2, `context <name> sets tls, so the broker must be an https
URL, not <url>`, before any call. A file that cannot be read, or a key that
does not match its certificate, is exit 2, `context <name>: tls: <reason>`,
naming the file and never its contents. The client follows no redirect under a
`tls` block, and the files are read once per client; a run does not watch them.

## Output and errors

`-o table|json` picks the output format; without the flag a run on a terminal
writes tables and a run on a pipe writes JSON. Errors go to stderr. A table
run writes one plain line, `eventctl: ...`. A JSON run writes one JSON object,
one line:

    {"error":{"category":"not_found","status":404,"code":null,"detail":"no topic answers","resource_type":"gts.cf.core.events.topic.v1~","resource_name":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}

The example is the wire answer: the broker's own 404, naming the topic it
does not serve. A not-found the CLI decides itself (`topic describe` of a
topic id nothing serves) carries the same fields with `status`: null.

Its fields, in wire order: `category`, `status` (the wire status when the
failure carried one, else null), `code`, `detail`, `resource_type`,
`resource_name`. `code` is always null in this version: the broker's machine
code is not carried across the SDK yet.

A bounded run's outcome is not an error: the `--idle-timeout` exit
(code 10) writes its plain `eventctl: ...` line in both output modes.

## Exit codes

| Code | Cause |
|---|---|
| 0 | success; a run whose stdout reader went away (`BrokenPipe`) also ends with 0 and no stderr line, for every command |
| 1 | `Internal`, `Unknown`, `DataLoss`, `Cancelled`; a CLI bug; a `consume` slot task that panicked |
| 2 | usage: bad flags, no context and no `--broker`, an unreadable `@FILE`, a config file past the 1 MiB cap, a credential refused for clear text |
| 3 | `Unauthenticated` (401); token acquisition failed; no credential; a `consume` run that ended on a 401 cause; a client-credentials client refused at start; an identity provider that did not answer within 60 s |
| 4 | `PermissionDenied` (403), including a `consume` run whose cause is a 403 |
| 5 | `NotFound` (`EventTypeNotFound`, `TopicNotFound`); a consume `--type` that is no GTS type id or that no event type answers (`TypeUnresolved`); a consume `--topic` that is no GTS instance id (`NotFound`) |
| 6 | `AlreadyExists`, `Aborted`, `FailedPrecondition` |
| 7 | `InvalidArgument`, `OutOfRange`; a local input refusal; a `type validate` mismatch |
| 8 | `ServiceUnavailable`, `DeadlineExceeded`, `ResourceExhausted`; transport failure; a `consume` run whose JOIN budget (first JOIN or re-JOIN) ran out with no auth cause |
| 9 | `Unimplemented` |
| 10 | `consume --count N`: `--idle-timeout` reached before N events |
| 128 + n | ended by signal n: 129 SIGHUP, 130 SIGINT, 143 SIGTERM (Unix); on Windows only Ctrl-C and Ctrl-Break, both 130 |

Notes on closed and stalling stderr: stdout never blocks a run; stderr can.

- clap's failed usage print to a closed stderr exits 1. The run's own error
  line to a closed stderr keeps the run's exit code.
- The run's error line to a full, unread stderr pipe blocks, and SIGINT then
  cannot end the run.
- A reader that can stall on stdout does not hold a `produce` or `consume`
  run past its bound. The CLI never flushes stdout after those two verbs
  return, and the exit does not wait on stdout. A stalled reader therefore
  ends the run at the run's own bound: `--idle-timeout D` for `consume`,
  otherwise the runner's.
- Keep stderr off a reader that can stall: the error line and the warnings
  of a run go to stderr, and a stderr pipe that can stall holds them, as the
  note above says.

## Consuming

`consume` creates one ephemeral consumer group per run and deletes it on
every end: the count, the idle timeout, a signal, a closed stdout, a
failure. Nothing survives a run on the broker but the events.

The group is journaled so the next run can delete what a killed run left
behind. The journal is a directory
`<data local dir>/eventctl/ephemeral-groups/<uuid>/`, one per context (one
per broker and identity when the run has no context), with one locked file
per group the process created. A file that stays behind means a run that
was killed, or one whose delete was refused. The next `consume` on the same
context sweeps before its own create: it deletes the dead groups and
removes their files, at most one delete request per kept file. The sweep
skips a `.tmp` file younger than 60 s (its creator is between opening the
file and taking its lock) and a file another live run still holds the lock
on.

Positions (`--from`, repeatable): `start` is the partition's retention
floor; `end` (the default) is only the events the broker admits after the
run's seek; `@RFC3339` and `@-DURATION` are the first event the broker
stored at or after that instant, by storage time, never by the producer's
`occurred_at`; `P:N` is the last `sequence` already processed on partition
`P`, delivery beginning after it. `P:N` needs exactly one topic in the run
and is the only form that may repeat.

Scopes: `--scope user` reads only the caller's own events and never a
tenant-wide one; `--scope tenant` (the default) reads every event of the
caller's tenant. The two event terms, above, decide what that means.

Buffering: the run buffers at most 64 events per partition, dropping the
stream at 51 buffered and resuming at 32, the SDK default's reduced
footprint, so a run that falls behind is shed early instead of buffering
events it cannot print.

## How long a consume can run

The SDK decides when a `consume` run ends on every failure path; the CLI has
no recovery machinery of its own. The arithmetic in the table uses the SDK's
REST defaults: a 35 s request timeout, up to 3 retries on the idempotent
methods, so one GET or DELETE that times out every time takes about 141 s;
16 further attempts for the first JOIN, and 16 to JOIN again for each loss of
the stream; at most 5 s of cleanup after the run's end. Before each of those
attempts the SDK waits. The longest wait doubles from 0.25 s to 5 s, and the
wait is random between half of the longest and the whole of it, so 16 waits
take 31.4 to 62.75 s in all, about 47 s on average. The table counts them as
62.75 s where requests time out. Times run from the first failed request,
except P0, from the command's start. The CI column is
`--count 1 --idle-timeout 30s`, whose idle clock starts at the command's
start, so it bounds the prepare phase too.

| # | Path | Hidden part (before the SDK sees the stream end) | The run ends (SDK alone): arithmetic and retry basis | Exit (SDK alone) | CI smoke check (`--count 1 --idle-timeout 30s`) | SDK limit |
|---|---|---|---|---|---|---|
| P0 | broker black-holed when `consume` starts (any credential) | - | the first request that gives up ends the command: with `--type`, the type read (a GET: 4 x 35 + 0.7 = about 141 s); with `--topic`, the group create (a POST: 35 s, not retried); before either, each journal entry being swept costs one DELETE (about 141 s each); client-credentials sign-in is bounded by 60 s | 8 | 10 at 30 s | - |
| P1 | refusals at once: re-JOIN 401 or 403, SEEK refused (`--from P:N` below retention), broker refusing connections, gateway 503 | 0.25 s + one GET with up to 3 retries: about 1 s; up to about 30 s when it is answered 503 with `Retry-After` of 10 s or more (3 x 10 s) | 16 fast refusals with 31.4 to 62.75 s of waits, then the exhaust LEAVE (a DELETE): fast, about 32 to 64 s; up to about 94 s when the LEAVE is answered 503 with `Retry-After` (64 + 3 x 10) | 3 (401; the #6171 text for an expired password), 4 (403), 7 (refused SEEK), 8 (503, refused connection) | 10 at 30 s; a refusal at once of the type read, the create or the prime ends at once with 3, 4 or 8, and so does a first JOIN refused with 401, 403 or any other answer that is not a transport failure, except 429 (P11), with that answer's code | - |
| P1b | first JOIN fails in transport: 503 (the broker's database is unavailable, for example), refused connection, timeout, an error answer whose body is no canonical problem, or no token from the identity provider (its waits: P3, P5) | none: no stream has opened | sent again after each failure: 17 JOIN POSTs with 16 waits; no LEAVE, since the client has no subscription to leave: about 31 to 63 s when each fails fast, 17 x 35 + 62.75 = about 658 s when each times out; a JOIN that is answered in between goes on as a normal run, with all 16 attempts to JOIN again. A JOIN whose answer is lost can leave a member on the broker, which keeps a share of the partitions until the broker removes it (its `join_timeout_secs`, 60 s by default) | 8 | 10 at 30 s | #6183 |
| P2 | broker restart that refuses connections | as P1 | down for less than about 31 s: the run goes on; down for 31 to 63 s: it depends on the random waits; longer: as P1, about 32 to 64 s (94 s with a 503 `Retry-After` LEAVE) | 8 | 0 if the event arrives within 30 s, else 10 at 30 s | - |
| P3 | client revoked mid-run (client credentials), from the first request after the cached token expired | up to 4 provider waits (the GET and its 3 retries), at most 4 x 30 = 120 s | 16 JOIN POSTs (1 wait each) + the exhaust LEAVE DELETE (up to 4 waits): 451 s (fresh watcher) to 600 s (watcher at its 30 s cap: 16 x 30 + 4 x 30), 720 s with the hidden part | 8, "the broker could not be reached, or the identity provider stopped issuing tokens; `eventctl auth login` tells which" | 10 at 30 s | #6183 |
| P4 | broker black-holed after a dropped connection (any credential) | the reconnect GET: 4 x 35 + 0.7 = about 141 s | 16 JOIN POSTs x 35 s (not retried) + 62.75 s of waits + the exhaust LEAVE DELETE (4 x 35 + 0.7 s): 560 + 62.75 + 141 = about 764 s; about 905 s with the hidden part | 8 | 10 at 30 s | #6183 |
| P5 | IdP outage after the token expired (client credentials) | 4 provider waits; each wait is one token attempt on the token-endpoint preset (30 s request timeout, 3 retries: 4 x 30 + 0.7 = about 121 s) plus the watcher's backoff of up to 30 s: about 151 s a wait; 4 x 151 = about 604 s | 16 JOIN waits + 4 LEAVE waits: 20 x 151 = about 3,020 s; about 3,624 s (1 h) with the hidden part | 8 | 10 at 30 s | #6183 |
| P6 | silent open stream: the broker stops sending frames, heartbeats included, without closing the connection | all of it: no frame, no TCP keepalive | never: the SDK has no frame-gap watchdog (the heartbeat count acts only on heartbeats that arrive) | - (only a signal ends it) | 10 at 30 s | #6182 |
| P7 | partially black-holed broker: the JOIN answers, the SEEK times out | the previous stream's end: about 1 s, or about 141 s when its reconnect GET also times out | 16 cycles of SEEK (a POST, 35 s, not retried) + the SEEK-failure LEAVE (a DELETE, 4 x 35 + 0.7 s) + the waits, then the exhaust LEAVE: 16 x (35 + 141) + 62.75 + 141 = about 3,020 s | 8 | 10 at 30 s | #6183 |
| P7b | partially black-holed broker: the JOIN and SEEK answer, the stream open times out | as P7 | the re-JOIN after the stream end spends attempt 1, then 16 cycles of the open (a GET, 4 x 35 + 0.7 = about 141 s) + the open-failure LEAVE (a DELETE: fast, or about 141 s when it also times out) + the next re-JOIN (attempts 2 to 17, the 17th refused by the budget); the budget is reset only by an opened stream; waits 62.75 s: 16 x 141 + 62.75 = about 2,319 s with a fast LEAVE, 16 x (141 + 141) + 62.75 = about 4,575 s (76 min) when the LEAVE also times out | 8 | 10 at 30 s | #6183 |
| P8 | stream open answers the head and sends no first frame | none | never: the first-frame wait has no timeout | - (only a signal ends it) | 10 at 30 s | #6182 |
| P9 | healthy quiet topic | - | does not end: the SDK drops and re-JOINs the stream about every 50 s (10 heartbeats at 5 s) and goes on | - | 10 at 30 s when the event never arrives; 0 when it does | - |
| P10 | slow stdout reader | - | does not end: the SDK drops the stream and drains its buffers; every drained event prints | - | 0 (one event is enough) | - |
| P11 | broker rate-limiting the consumer (429 with `Retry-After` 10 s or more) | a GET answered 429: up to 30 s | each request, POST included, is retried on 429: 3 x 10 = 30 s. A type read, create, prime or first JOIN that stays at 429 with a canonical problem body, as the broker answers, ends the run after those 30 s, with no re-JOIN and no LEAVE; a first JOIN with any other body is a transport failure (P1b): 17 x 30 + 62.75 = about 573 s. A running consumer: 16 x 30 + 62.75 = about 543 s, + the exhaust LEAVE answered 429, 30 s: about 573 s | 8 (`ResourceExhausted`; `ServiceUnavailable` when the body is no canonical problem) | 10 at 30 s | #6183 |

Longest when the SDK alone decides and only broker requests time out: a run
whose stream never opens. 16 first JOINs time out and the 17th is answered
(16 x 35 + 62.75 = about 623 s); then 17 stream opens time out, each with a
LEAVE that times out (17 x (141 + 141) + 62.75 = about 4,857 s): together
about 5,480 s (91 min). A run that also waits for tokens from the identity
provider (P3, P5) can take longer. P6 and P8 never end.

Two SDK limits are behind the long and endless rows: #6182, a stream that
goes silent without closing is never detected (P6, P8), and #6183, recovery
is bounded by attempts, not by time, so a failing consumer can run for many
minutes (P1b, P3, P4, P5, P7, P7b, P11). When either lands, this table
changes; the CLI does not.

With `--count N --idle-timeout D`, a run that prints nothing ends at `D`
with exit 10, the prepare phase included, unless the SDK or a refusal
ends it before `D`. It then exits with the code of its cause: a refusal at
once of the type read, the create, the prime or the first JOIN ends it at
once, and the table gives the time of every other path. When the JOINs fail
at once, but not with a refusal that ends the run, a `D` of less than about
31 s always ends the run with 10. With a longer `D` the 16 waits (31 to
63 s) can end first, and the run then exits with the code of its cause;
which comes first depends on the random waits and on when the JOINs began to
fail. Without `--count`, an idle run exits 0, so a CI check always passes
`--count`.

## Bounding a consume in CI

On a shared environment, take the start position before the produce, a
minute early to absorb clock skew between the runner and the broker's
storage time (`@RFC3339` is by storage time), and match the produced id. The
`timeout` fails at 120 s at most; without it, a busy shared topic can keep
the pipeline printing past its bound:

    set -euo pipefail
    t0=$(date -u -d '-1 min' +%Y-%m-%dT%H:%M:%SZ)
    id=$(eventctl produce --data @event.json -o json | jq -r .id)
    timeout -k 10s 120s eventctl consume --type "$T" --from "@$t0" --idle-timeout 30s \
      | grep -m1 -F "\"id\":\"$id\""

(`date -d` is GNU date; on BSD and macOS runners, `date -u -v-1M
+%Y-%m-%dT%H:%M:%SZ`.) When the event prints, `grep -m1` exits on the first
match and closes the pipe, `consume` ends at its next write with exit 0 or
at its idle with exit 0, and the pipeline passes. When the event never
prints, `consume` idles out at 30 s with exit 0, `grep` exits 1, and the
pipeline fails; when `produce` or `consume` fails, `-e` and `pipefail` fail
the pipeline too.

On an environment of its own, `consume --type "$T" --from "@$t0" --count 1
--idle-timeout 30s` is enough: exit 10 when nothing arrives.

A wall-clock limit that does not depend on the SDK is the runner's job or
`timeout(1)`'s: `timeout -k 10s 120s eventctl consume ...` sends SIGTERM at
120 s, the run does its bounded cleanup and exits, and `timeout` exits 124.
On Windows runners, the job's own timeout.

## Re-running a pipe produce

`generator | eventctl produce` publishes one event body per stdin line.
Publishing is stateless: the broker does not deduplicate, so re-running the
pipe stores its events again.

The stderr lines of an ended run name the line to re-run from, as
`tail -n +N`: a refused line names itself, a broker refusal names the first
line of the refused range, an interrupt names the first line read and not
sent, and an abandoned request or a transport failure names the first line
whose outcome is unknown. At most one line the tool had already read may be
missing from the reported range; re-running from one line earlier is safe
but may store one duplicate.

Replaying a `consume` output through `produce` needs the read-only members
removed first; the CLI never strips them silently:

    jq -c 'del(.partition,.sequence,.sequence_time,.meta)'

## Gaps the CLI reports instead of faking

| Verb | Missing | Tracked |
|---|---|---|
| `topic describe` | the topic's partition count; it is not in the topic's shape | #6169 |
| `context show` | the resolved `registry` key; it is not among the report's rows | not filed |
| - | group offsets and lag; no route reads group cursors | not filed |
| - | "may I produce or consume X"; no route asks the PDP for the caller | #6170 |
| - | reading stored events outside a subscription; no route | not proposed |

No verb stands in for one of these.

## Why there is no wire-level trace

`--debug` writes one stderr line per call the CLI itself issues: the method, the
host and port, the outcome and the elapsed time. The consumer's stream traffic
and the SDK's internals (its type cache and re-JOIN bookkeeping) are not logged.
It never turns on the SDK's wire log, which prints request bodies and stream
frames, event `data` included. There is no flag for a wire-level trace.
