# eventctl

## What eventctl is

eventctl is the Event Broker's command-line client. It runs the verbs listed
below: reads of the topics and event types the broker serves to the caller,
reads of the types registry, the config file's contexts, and the principal's
identity and token. It is safe to script: the exit codes are listed below, the
output is a table on a terminal and JSON on a pipe, and no error line quotes a
credential or an identity value.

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

The registry view's fields are the registry's own: `content`,
`resolved_schema` and `effective_traits` as the wire serves them, and the
registry rows' JSON is re-serialized with sorted key order, so a row's key
order is not the registry's.

A known gap: `context show` reports the settings it resolved when it landed;
the context's `registry` key is not among its rows yet.

The global flags, usable before any subcommand:

- `--broker URL` and `--registry URL`, the two endpoints;
- `--config FILE`, the config file to read instead of the default one;
- `--context NAME`, the context to select;
- `-o table|json`, the output format;
- `--debug`, one stderr line per SDK call, below.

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
- `allow-insecure-http`, below.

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

## `allow-insecure-http`

A credential is never sent over `http://` to a non-loopback host: the run ends
with exit 2 before any call, unless the selected context sets
`allow-insecure-http: true`. Loopback means a literal loopback IP
(`127.0.0.0/8`, `::1`) or the name `localhost`; no name is resolved, so any
other name is remote. The same key covers the registry endpoint, which
receives the caller's bearer too.

## Output and errors

`-o table|json` picks the output format; without the flag a run on a terminal
writes tables and a run on a pipe writes JSON. Errors go to stderr. A table
run writes one plain line, `eventctl: ...`. A JSON run writes one JSON object,
one line:

    {"error":{"category":"not_found","status":404,"code":null,"detail":"no topic answers","resource_type":"gts.cf.core.events.topic.v1~","resource_name":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}

Its fields, in wire order: `category`, `status` (the wire status when the
failure carried one, else null), `code`, `detail`, `resource_type`,
`resource_name`. `code` is always null in this version: the broker's machine
code is not carried across the SDK yet.

## Exit codes

| Code | Cause |
|---|---|
| 0 | success; a run whose stdout reader went away (`BrokenPipe`) also ends with 0 and no stderr line, for every command |
| 1 | `Internal`, `Unknown`, `DataLoss`, `Cancelled`; a CLI bug; a `consume` slot task that panicked |
| 2 | usage: bad flags, no context and no `--broker`, an unreadable `@FILE`, a credential refused for clear text |
| 3 | `Unauthenticated` (401); token acquisition failed; no credential; a `consume` run that ended on a 401 cause; a client-credentials client refused at start; an identity provider that did not answer within 60 s |
| 4 | `PermissionDenied` (403), including a `consume` run whose cause is a 403 |
| 5 | `NotFound` (`EventTypeNotFound`, `TopicNotFound`) |
| 6 | `AlreadyExists`, `Aborted`, `FailedPrecondition` |
| 7 | `InvalidArgument`, `OutOfRange`; a local input refusal; a `type validate` mismatch |
| 8 | `ServiceUnavailable`, `DeadlineExceeded`, `ResourceExhausted`; transport failure; a `consume` run whose re-JOIN budget ran out with no auth cause |
| 9 | `Unimplemented` |
| 10 | `consume --count N`: `--idle-timeout` reached before N events |
| 128 + n | ended by signal n: 129 SIGHUP, 130 SIGINT, 143 SIGTERM (Unix); on Windows only Ctrl-C and Ctrl-Break, both 130 |

Two notes on closed and stalling stderr:

- clap's failed usage print to a closed stderr exits 1, while the run's own
  error line to a closed stderr keeps the run's exit code.
- The run's error line to a full, unread stderr pipe blocks, and SIGINT then
  cannot end the run.

## The two event terms

An event with no `subject_owner` is a **tenant-wide** event: it is delivered to the readers of its tenant that the PDP permits to consume it, and a reader that asks only for its own events (`OnlyMine`) never receives it. An event type is **user-scoped** when every event of it carries a `subject_owner`. The broker enforces that only for a type whose partition key is `/subject_owner` (an unowned event is refused with `400 PartitionKeyUnresolved`); for any other type it is the producers' and the PDP's rule.

## Gaps the CLI reports instead of faking

| Verb | Missing | Tracked |
|---|---|---|
| `topic describe` | the topic's partition count; it is not in the topic's shape | #6169 |
| - | group offsets and lag; no route reads group cursors | not filed |
| - | "may I produce or consume X"; no route asks the PDP for the caller | #6170 |
| - | reading stored events outside a subscription; no route | not proposed |

No verb stands in for one of these.

## Why there is no wire-level trace

`--debug` writes one stderr line per SDK call: the method, the host and port,
the outcome and the elapsed time. It never turns on the SDK's wire log, which
prints request bodies and stream frames, event `data` included. There is no
flag for a wire-level trace.
