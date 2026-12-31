# Task Engine example: report export

A small gear that shows how to use the Task Engine from another gear:

| Step | Where | What it shows |
|------|-------|---------------|
| Declare a task type | [`src/gts.rs`](src/gts.rs) | A JSON Schema derived from the base task type, with retry and timeout settings in `x-gts-traits` |
| Write the work | [`src/handler.rs`](src/handler.rs) | A `TaskHandler`: progress, entries, cancel, shutdown, retryable and final errors |
| Run a worker | [`src/gear.rs`](src/gear.rs) | A `Worker` over `TaskEngineApi` from the `ClientHub`, started and stopped with the gear |

The worker here runs in the same process as the engine. A worker in a
process of its own uses the same `Worker` and the same handler; it only
gets its `TaskEngineApi` from `TaskEngineRestClient` instead of the
`ClientHub`.

## Run it

Start the example server with the engine, this gear and the development
authentication and authorization plugins:

```bash
cargo run --bin cf-gears-example-server --features task-engine-example,static-authn,static-authz -- --config config/quickstart.yaml run
```

`config/quickstart.yaml` turns gateway authentication off, so every request
runs as the default subject of the default tenant. The example worker acts
as the same subject, so it sees the tasks you create.

Create a task. The `Idempotency-Key` header is required: sending the same
request again returns the same task.

```bash
curl -s -X POST http://127.0.0.1:8087/cf/task-engine/v1/tasks -H 'content-type: application/json' -H 'Idempotency-Key: demo-1' -d '{"type":"gts.cf.core.tasks.task.v1~cf.examples.reports.export.v1~","input":{"report_id":"q3-sales","rows":1200}}'
```

The answer has the `id` of the task. Read the task; after about a second
its `state` is `completed` and `result.output` has the checksum:

```bash
curl -s http://127.0.0.1:8087/cf/task-engine/v1/tasks/<id>
```

Read its history and what the worker attached to it:

```bash
curl -s http://127.0.0.1:8087/cf/task-engine/v1/tasks/<id>/events
```

```bash
curl -s http://127.0.0.1:8087/cf/task-engine/v1/tasks/<id>/entries
```

## Things to try

The handler reads the `report_id` to show different endings:

| `report_id` | What happens |
|-------------|--------------|
| `flaky-...` | The first attempt fails with a retryable error. The engine queues the task again after 2 seconds and the second attempt succeeds. The history shows `taskRetrying`. |
| `missing-...` | The attempt fails with an error that is not retryable. The task ends as `failed` with `REPORT_NOT_FOUND`. |
| `slow-...` | The export takes about 10 seconds: time to cancel it. |
| anything else | The export succeeds in about a second. |

Cancel a slow task while it runs. The worker hears of it with its next
heartbeat (2 seconds in this example), stops, and the task ends as
`cancelled`:

```bash
curl -s -X POST http://127.0.0.1:8087/cf/task-engine/v1/tasks/<id>/cancel -H 'content-type: application/json' -d '{"mode":"requested","reason":"not needed"}'
```

An input that does not match the schema of the type is refused with `400`
before a task exists: try an input without `report_id`.

Hold the queue, create a task, and see that it stays `queued` until the
queue is released:

```bash
curl -s -X POST 'http://127.0.0.1:8087/cf/task-engine/v1/admin/queues/gts.cf.core.tasks.queue.v1~cf.core.tasks.default.v1/hold' -H 'content-type: application/json' -d '{"reason":"maintenance"}'
```

```bash
curl -s -X POST 'http://127.0.0.1:8087/cf/task-engine/v1/admin/queues/gts.cf.core.tasks.queue.v1~cf.core.tasks.default.v1/release' -H 'content-type: application/json' -d '{}'
```

## Configuration

The gear reads `gears.task-engine-example.config`; every setting has a
default (see [`src/config.rs`](src/config.rs)).

| Setting | Default | Meaning |
|---------|---------|---------|
| `worker_enabled` | `true` | With `false` the gear only declares the task type |
| `declare_type` | `true` | With `false` the gear does not declare the task type; for a process that only runs the worker |
| `queue` | the default queue | The queue the worker takes tasks from |
| `worker_id` | `report-export-1` | The name of the worker; it shows in the task |
| `concurrency` | `2` | Tasks run at once |
| `tenant_id`, `subject_id` | the default tenant and subject | The caller the worker acts as |
| `step_delay_ms` | `200` | Pause after each of the five steps |
| `heartbeat_interval_ms` | `2000` | Time between heartbeats |

## Publish the task events

Every change of a task is written to its history. The engine can also
publish these events to the Event Broker, so other gears can react to them.
It is off by default. To turn it on:

1. Build the server with the broker in it:

   ```bash
   cargo build --bin cf-gears-example-server --features task-engine-example,task-engine-events,static-authn,static-authz
   ```

2. In `config/quickstart.yaml`, uncomment `event_producer` under
   `task-engine`:

   ```yaml
   task-engine:
     config:
       event_producer:
         enabled: true
         producer_tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
   ```

All events go to the one topic
`gts.cf.core.events.topic.v1~cf.core.tasks.task_events.v1`; they differ by
their event type. To keep some event types out of the broker, list them:

```yaml
task-engine:
  config:
    event_producer:
      enabled: true
      suppressed_event_types:
        - "gts.cf.core.events.event.v1~cf.core.tasks.task_claimed.v1~"
        - "gts.cf.core.events.event.v1~cf.core.tasks.wait_*"
```

A suppressed event stays in the history of its task. An entry that names no
event type of the engine stops the start. The events of
one task arrive in the order they happened, and the identifier of a
published event is the identifier of the event in the task history.

Things to know:

- **The engine publishes as one subject for all tenants.** The policy of the
  deployment must let that subject publish to the topic. The default is a
  platform subject with the nil tenant. The static development policy knows
  only tenant subjects, which is why the quick start sets
  `producer_tenant_id`.
- **An event is written in the transaction of its change.** If the event
  cannot be written, the change is rolled back.
- **Right after the start, changes may be answered `503`.** The engine waits
  until the broker knows its topic; this takes a moment.

## Run the worker as its own process

The worker does not need the engine in its process. The gear declares
`#[toolkit::consumes(contract = task_engine_sdk::TaskEngineApi, from =
"task-engine")]`, and the framework gives it the local client or the REST
client. The handler code is the same.

1. Start the engine as above, but without the worker: set
   `task-engine-example.config.worker_enabled: false`. This process still
   declares the task type.

2. Build a server that has the example gear and not the engine:

   ```bash
   cargo build --bin cf-gears-example-server --features task-engine-worker,static-authn,static-authz
   ```

3. Give it its own `home_dir` and port, and tell it where the engine is:

   ```yaml
   task-engine-example:
     clients:
       consumes:
         task-engine:
           endpoint: "http://127.0.0.1:8087/cf"
     config:
       worker_id: "remote-worker-1"
       declare_type: false
   ```

   Without `endpoint` the worker finds the engine through the directory of
   the deployment.

A task you create on the engine is now claimed and completed by
`remote-worker-1` in the other process; its history shows the worker.

`declare_type: false` is needed because exactly one process declares the
task type: the one whose Types Registry the engine reads.

## What a handler must keep in mind

- **A task can run more than once.** After a crash or a lost lease the
  engine gives the task to another worker. Make the effects of a handler
  safe to repeat: this example returns the same checksum on every attempt.
- **Stop when the lease is lost.** The runtime drops the attempt when
  `run.lost()` fires; a handler that does long work of its own checks it too.
- **Say whether an error may pass.** `retryable: true` lets the engine try
  again by the retry rule of the type; `retryable: false` ends the task.
