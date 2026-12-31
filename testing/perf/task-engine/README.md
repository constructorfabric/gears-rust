# Performance tests of the Task Engine

These tests show how fast the Task Engine works, and how its speed changes when it has more and more tenants with their
tasks. The volume of all charts is the number of tenants in the database.
They use the growth model of [the performance tests](../README.md): read that page first, it explains the words
"suite", "fill test", "probe test", "round", "worker", and "volume".

## How to run

```bash
cd testing/perf/task-engine
python3 -m venv .venv && .venv/bin/pip install -r ../perfkit/requirements.txt
.venv/bin/python pt_suite_task_engine.py --quick --new-db
```

| Option | What it does |
|--------|--------------|
| `--quick` | A short run: 2,000 new tenants in a round, 4,000 tenants at the end |
| No `--quick` | The full run: 40,000 new tenants in a round, 2,000,000 tenants at the end. This is 50 rounds |
| `--batch 10000` | New tenants in a round. At least 1,008, because the read tests need the tenants of the first round |
| `--target 500000` | Stop at this number of tenants |
| `--new-db` / `--existing-db` | Start with an empty database, or go on with the tasks of the previous run |
| `--skip-build` | Use the server image of the previous run |
| `--only create,process` | Run only these tests. The names are `create`, `process`, `connections`, `claim-idle`, `claim-blocked`, `timer`, `read-task`, `read-events`, `read-search`, `read-count`, and `read-replay`. The beginning of a name is enough |
| `--load-percents 5` | The part of all tenants that connect in the test `connections`. `1,5` runs it two times in a round |
| `--connections-per-runner 25000` | The highest number of connections of one client container |
| `--stage-timeout 600` | The longest time of one stage of the test `connections`, in seconds |
| `--input-size 512` | The size of the input of a task, in bytes |
| `--probe-duration 3` | How long one read or claim step runs, in seconds |
| `--short-pause 1` | The pause between the steps of one read or claim test, 0.5 seconds by default. The other steps wait `--pause`, 0.5 seconds too. After it, each step waits until the server and the database are quiet |
| `--pt-to-file out.json --metrics-url ""` | Write the results to a file and do not send them to PerfTracker |

All other options are the options of [perfkit](../perfkit/README.md).

## The data

**Tenants and users.** The Task Engine has no list of tenants: a tenant exists for it from its first task. So the fill test
creates two tasks for every new tenant. One is the first task of this tenant. The other one goes to a busy tenant.

| Size | Tenants | Tasks of one tenant at 2,000,000 tenants | Users in one tenant |
|------|---------|------------------------------------------|---------------------|
| Small | All other tenants, more in every round | 1, and a few more from the test `connections` | 1 |
| Medium | 900 | About 740 | 4 |
| Large | 100 | About 13,300 | 20 |

The busy tenants are tenants of the first round. Inside a busy tenant, the users are not equal: a few users create most of
the tasks.

The configuration of the server does not list the tenants and the users. Two plugins for load tests compute them:
[synthetic-tr-plugin](../../../gears/system/tenant-resolver/plugins/synthetic-tr-plugin/README.md) serves a root tenant
and up to 10,000,000 other tenants, and
[synthetic-authn-plugin](../../../gears/system/authn-resolver/plugins/synthetic-authn-plugin/README.md) reads the
tenant and the user from the token. The first 10,000 tenants belong to a partner. All numbers are in
[lib/world.py](lib/world.py).

**Task types and queues.** Tasks have three types (`export` 60%, `import` 30%, `cleanup` 10%) and go to one queue.
Three more queues serve special tests: a queue with a limit of 4 running tasks, a queue for scheduled tasks, and a queue
for the connected tenants.

**What happens to a task.** The number of a task decides what happens to it, so each run gives the same mix:

| Share | State at the end | Who makes it |
|-------|------------------|--------------|
| 95% | `completed` | `process`: claim, start, report progress, complete |
| 1% | `running` | `process`: claim, start, send a heartbeat, and leave |
| 1% | `waiting` | `process`: claim, start, wait for a timer in the year 2099 |
| 1% | `failed` | `process`: claim, start, report an error that cannot be retried |
| 1% | `cancelled` | `create`: cancel at once after the create |
| 1% | `scheduled` | `create`: the task has a start time in the year 2099 |

**First tasks.** Before the first round, the suite creates 60 tasks in each of 24 tenants (8 of each size). These
tasks have every state. The read tests use these tenants, so each read test finds data from the first round.

## The tests

One round runs all tests in this order. All of them have a [fixed load](../README.md#fixed-load-and-progressive-load) of 1,
8, and 64 workers, except the test of the connected tenants: it has a progressive load of 5% of all tenants.

| Test | Kind | What it measures |
|------|------|------------------|
| `create a task`, `cancel a queued task` | Filler | The new tenants of the round. Rate of creates. Latency of a create and of a cancel of a queued task |
| `process a task`, and each request of a worker: `claim a task`, `start a task`, `report progress`, `complete a task`, `report a failed task`, `let a task wait`, `send a heartbeat` | Probe | Rate of the whole work on a task. Latency of each request of a worker: claim, start, progress, complete, fail, wait, heartbeat |
| `connect a tenant`, `wait for a task`, `deliver a task to a waiting client`, `create a task`, `claim a task`, `report progress`, `send a heartbeat`, `complete a task` | Probe, progressive load | 5% of all tenants connect at the same moment, and each gets one task while it waits, and then runs one of its own. See [below](#the-connected-tenants) |
| `claim from an empty queue, one tenant` | Probe | Workers of one tenant ask for work when there is none |
| `claim from an empty queue, 1K tenants` | Probe | The same, but each claim comes from a different tenant |
| `claim from a queue at its limit` | Probe | The queue has tasks, but its limit of running tasks is reached. The server answers 429 |
| `start a scheduled task` | Probe | How late a worker gets a task after its start time. The worker waits with a long-poll claim |
| `get a task` | Probe | Get one task by its id |
| `get the history of a task` | Probe | Get the events of one task |
| `search the 50 latest tasks` | Probe | The first page of the list |
| `search running tasks` | Probe | A filter that matches 1% of the tasks |
| `search failed tasks` | Probe | The same, for tasks that have ended |
| `search completed tasks of one type` | Probe | Two filters and a different order: latest finished first |
| `search 5 pages` | Probe | Five pages, one after another, with the cursor |
| `count the tasks` | Probe | The count of the tasks of a tenant |
| `create a task again` | Probe | A create with a used idempotency key. The server must find the first task and return it |
| `search the 50 latest tasks` and `count the tasks`, `all tenants of a partner` | Probe | The caller sees the tasks of the 10,000 tenants of the partner |

Each read test runs for a small, a medium, and a large tenant.

The names in PerfTracker follow the [common pattern](../README.md#the-names-of-the-tests): `Filler, fixed load: create a task, rate`,
`Probe, fixed load: get a task, small tenant, latency`, or `Probe, progressive load: create a task, rate`. So "create a task" of
the filler and of the connected tenants are two different tests.

The suite checks the answers, not only the time. Examples: a worker must get the task of its own tenant, a search by
state must return only that state, and a create with a used key must return the first task. After the `process` test,
the suite also counts the tasks of each state in the database and compares the numbers with the plan.

## The connected tenants

This test shows what happens when many tenants are online at the same time, and all of them do the same thing at the same
moment. The load is progressive: 5% of all tenants, so 1,000 connections in the first round and 100,000 in the last one.

Every tenant has one client with one connection. A stage begins when all clients have ended the one before. There is no slow
start and no pause. All stages use the connections of the first one.

| Stage | What each client does | Charts |
|-------|-----------------------|--------|
| 1 | Connects, and gets the answer to one small request | Open connections, failed connections, latency |
| 2 | Waits for a task: asks for work 3 times, when there is none. Each request waits 5 seconds | Rate, latency |
| 3 | Waits for a task, and gets one: the suite creates one task for each client | Rate, latency |
| 4 | Starts and completes the task that it got | Rate, latency |
| 5 | Creates one task | Rate, latency |
| 6 | Claims its task | Rate, latency |
| 7 | Starts its task (not in the charts), and reports progress | Rate, latency |
| 8 | Sends one heartbeat for its running task | Rate, latency |
| 9 | Completes its task | Rate, latency |
| 10 | Disconnects | |

How to read the results:

- **The latency** is the time from the start of the stage until the client has done its work, with all tries and pauses. All
  clients begin together, so most of this time is waiting. `request_p95` in the details is the time of only the one request
  that did the work.
- **The rate** is the number of clients that did the work, divided by the time until the last one did it. One slow client at the
  end makes the rate lower.
- **`wait for a task` is different,** because the clients want to wait. The rate is the number of answers in a second: about a
  fifth of the clients, when the server keeps up. The latency is only the time that the server adds to the 5 seconds.
  The server holds at most 10,000 waiting claims (`claim_parked_max`). The other clients get an empty answer at once and
  come back after 4 to 12 seconds. `held_claims` and `answers_not_held` count both. This stage takes 15 to 30 seconds.
- **`deliver a task to a waiting client` is different too.** The latency is the time from the request that creates a task until
  the waiting client has it. The clients use their connections to wait, so about 64 other connections create the tasks, as fast
  as the server takes them. The first task comes when all clients wait. The rate is the number of tasks, divided by the time
  from the first create until the last client has its task. With more than 10,000 clients, the server does not hold all of
  them. The others get their task only when they come back, so expect up to 12 seconds for them (`answers_not_held`).
- **A refused request is not an error.** The server answers 429 when it has too many requests at the same time. The client
  waits as long as the server says, up to two times longer, and tries again. `refused_requests` counts these answers.
- **Two settings of the server make the clients come in waves.** The listen queue of the API gateway has 128 places
  (`TcpListener::bind` of tokio). When more clients connect in one moment, the kernel drops the others, and they try again
  after 1 second. And Task Engine works on 512 requests at the same time (`admission.max_inflight_requests`). A request that
  gets no place in 100 ms gets 429 with `Retry-After: 1`. So with 1,000 clients, a stage takes about 2 seconds, although the
  server needs less than 1 second for the work.
- **Everything else is an error:** a lost connection, a status like 500, or a client that did not end the stage in
  `--stage-timeout`. The details have the number of each kind, and "Client logs" has the first ones.
- After the last stage, the suite counts the completed tasks in the database, and compares the number with the clients.

**The client runners.** k6 can't open 100,000 connections, so this test has its own program in [clients](clients). One IP
address has ports for about 60,000 connections to one server, so the suite starts several containers with it,
`task_engine_perf_clients_01` and more. Each has up to 25,000 clients, 2 CPUs, and 1 GB. The suite tells all of them to begin
a stage at the same moment, and adds their numbers. The connections stay inside of Docker.

## The expected growth

The suite says how each chart should change when the number of tenants grows, see
[the expected growth](../perfkit/README.md#the-expected-growth). PerfTracker shows the allowed zone, and lists the charts with points out of
it under "Problems".

| Charts | Expected | Why |
|--------|----------|-----|
| All rates with a fixed load, except the ones below | Flat, within 20% | The work of one request does not depend on the number of tenants |
| All latencies with a fixed load, except the ones below | Flat, within 30% | The same |
| Latency of `count the tasks` for medium and large tenants | Linear growth, within 30% | The server counts all tasks of the tenant, and a busy tenant gets more of them. It stops at 10,000 |
| Latency of `search running tasks` and `search failed tasks` for large tenants | Linear growth, within 30% | They have fewer than 50 such tasks until about 750,000 tenants, so the page gets longer |
| Latency of `search 5 pages` for medium tenants | Linear growth, within 30% | They have fewer than 250 tasks until about 560,000 tenants |
| `connect a tenant`, open connections | Linear growth, within 5% | It is 5% of all tenants |
| `connect a tenant`, failed connections | Always 0 | |
| Latencies of the connected tenants, from `deliver a task to a waiting client` on | Linear growth, within 30% | All clients begin together, so the last one waits for all others |
| Rate of `claim a task` and `deliver a task to a waiting client` of the connected tenants | Flat, within 20% and 30% | The server always has enough clients, so this is what it can do |

These charts have no expectation:

- **The rates of the four growing reads above.** They fall when the latency grows, and the latency already shows it.
- **`connect a tenant`, latency.** It is about 50 ms or about 1 second, because dropped connections try again after 1 second.
- **`wait for a task`.** The server holds up to 10,000 waiting claims, and works in another way when more clients come.
- **The other rates of the connected tenants.** These stages take only some waves of 1 second, so the rate jumps from wave to wave.

## The dashboard

The link `Task Engine performance` of the job opens the dashboard of the gear in Grafana: the created, claimed, and ended tasks,
the latency of each request, what the claims return, the lateness of scheduled tasks, and the errors and refused requests. It
is [grafana/task-engine-perf.json](grafana/task-engine-perf.json). The suite sends it to PerfTracker at every start, see
[the dashboard of a gear](../perfkit/README.md#the-dashboard-of-a-gear). The clients of the test `connections` send no metrics,
so the dashboard shows only what the server says about them.

## The difficult places that the tests cover

- **Claims when there is no work.** Most workers of a real system wait most of the time. These claims must not read
  the database (ADR-0020).
- **Many claims for few tasks.** With 64 workers, several claims select the same task, and only one gets it.
- **A queue at its limit.** Claims come all the time, but no task can start.
- **Many tenants at once.** 5% of all tenants send their requests at the same moment.
- **A hot tenant.** 100 tenants own a third of the tasks. Their lists are long, and their workers compete.
- **A caller that sees many tenants.** The access filter of the search has 10,000 tenant ids.
- **Rare states in a large table.** Running, waiting, and failed tasks are 1% each.
- **Tasks that stay open.** Running, waiting, and scheduled tasks stay in the tables of live tasks during the whole run.
- **Repeated creates.** The server must find a used idempotency key between all keys of the last 7 days.

## Limits of this suite

- No user of the tests sees all tenants. The access filter has one value for each tenant, and PostgreSQL takes at most 65,535
  values in one statement. So the administrator sees 10,000 tenants at every volume.
- The tests do not show how long the task of a client that disappeared needs to reach another client.
- The server is one node. The tests do not show how several nodes share the work.
- The database is PostgreSQL only.
- A search sees the tasks of the last 7 days, and counts not more than 10,000 tasks. These are defaults of the engine.
- Retries, child tasks, pause and resume, and the publishing of events are not measured.
- The lease of a worker session is 30 days in [config/server.yaml](config/server.yaml), so that the tasks that stay
  running are not taken back. Because of this, the tests do not measure the recovery of lost workers.
- [perfkit](../perfkit/README.md) is not in the repository yet. This suite needs it in `testing/perf/perfkit`.

## What the suite leaves

The containers `task_engine_perf_server`, `task_engine_perf_database`, `task_engine_perf_client`, and the client runners stop at the end
of a run, unless you give `--keep`. The Docker volume `gears-perf-task-engine_database` stays, so that
`--existing-db` can go on with its tasks. `--new-db` removes it.
