// The node lane for the page's direct broker feed: one process hosts the
// consumer under test and an in-process loopback HTTP fake of the broker's
// endpoints. The carrier mirrors `page.js`'s broker-feed mapping (`authorized`
// with the bearer header, the reducer's reads performed against real HTTP, the
// answers fed back as inputs, the checkpoints in a memory storage seam);
// `broker-feed.js` is imported directly. No broker binary, no container: the
// fake is a Node `http.Server` on a loopback port, and the whole lane runs in
// milliseconds on every `npm test`. The real-broker semantics stay with the
// process tests and the e2e suite.
//
// Every fake handler is written from the endpoint it mirrors and carries that
// source as a comment; where the fake cannot mirror the broker, the handler
// says so in one line. The fake is not more permissive than the broker: a
// body the broker refuses fails here, at the status the broker answers.
import http from "node:http";
import { afterAll, afterEach, beforeEach, describe, expect, test } from "vitest";
import { FIRST_BACKOFF_MS } from "./feed.js";
import { COMPLETED_TYPE, TOPIC, initialState, reduce } from "./broker-feed.js";
import { SseParser } from "./sse.js";

// The REST surface, as `page.js:12-15` addresses it (those constants are not
// exported, so the lane states them once and asserts every request's URL).
const GROUPS = "/event-broker/v1/consumer-groups";
const SUBSCRIPTIONS = "/event-broker/v1/subscriptions";
const SSE = "/event-broker/v1/events:sse";
const READ_SUBSCRIPTION = (id) => `${SUBSCRIPTIONS}/${encodeURIComponent(id)}`;
const SEEK = (id) => `${SUBSCRIPTIONS}/${encodeURIComponent(id)}:seek`;
const STREAM = (id) => `${SSE}?subscription=${encodeURIComponent(id)}`;
// The count read the broker feed's replay issues (`page.js:15, page.js:415-420`),
// served by the example's own api (`reports/reports/src/api/rest/reads.rs:40-47`).
const TENANT_ACTIVITY = "/reports/v1/tenant-activity";

// The storage seam's key prefix (`page.js:11`).
const BROKER_KEY_PREFIX = "expense-reports.broker-feed.";

// Deterministic ids and timestamps, in the shapes the broker mints.
const TENANT = "12000000-0000-4000-8000-000000000001";
const OWNER = "13000000-0000-4000-8000-000000000001";
const CREATED_AT = "2026-12-03T10:00:00Z";
const groupMinted = (n) =>
  `gts.cf.core.events.consumer_group.v1~41000000-0000-4000-8000-00000000000${n}`;
const subscriptionMinted = (n) => `55000000-0000-4000-8000-00000000000${n}`;
const EVENT_1 = "31000000-0000-4000-8000-000000000001";
const EVENT_2 = "31000000-0000-4000-8000-000000000002";
const EVENT_3 = "31000000-0000-4000-8000-000000000003";

// The canonical problem bodies the fake answers. The canonical renderer's
// `detail`/`instance`/`context` are not mirrored - the status and the error
// family are what the carrier steps on, and `page.test.js:117-121` pins the
// same shape for the broker's refused seek.
const PROBLEM = {
  invalidArgument: (status) => ({
    type: "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
    title: "Invalid Argument",
    status,
  }),
  notFound: {
    type: "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
    title: "Not Found",
    status: 404,
  },
  failedPrecondition: (status) => ({
    type: "gts://gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~",
    title: "Failed Precondition",
    status,
  }),
};

// The broker's answers, as the process tests meet them: a seek the broker
// refuses (`page.test.js:117-121`), a seek on an unassigned partition
// (`domain/delivery.rs:1639-1651` - the `failed_precondition` category with
// the wire status overridden to 409, the override set named in
// `api/rest/error.rs:4-10`) and a stale `topology_version` (412,
// `error.rs:119-123` maps the mismatch to `failed_precondition`).
const SEEK_REFUSED = PROBLEM.invalidArgument(400);
const SEEK_UNASSIGNED = PROBLEM.failedPrecondition(409);
const SEEK_STALE = PROBLEM.failedPrecondition(412);

// ---------------------------------------------------------------------------
// The fake broker
// ---------------------------------------------------------------------------

// One in-process broker: the routes the carrier calls, each handler written
// from its served source and refusing what the broker refuses.
class BrokerFake {
  #server;
  #groups = new Map();
  #subscriptions = new Map();
  #streams = [];
  // Per-scenario knobs, each restored by `beforeEach`: a rebalance the fake
  // applies at the first seek (the version moves between JOIN and SEEK), and
  // a seek the fake refuses with the served body, once.
  staleNextSeek = false;
  refuseNextSeekWith = null;
  url = null;

  async start() {
    this.#server = http.createServer((req, res) => {
      const chunks = [];
      req.on("data", (chunk) => chunks.push(chunk));
      req.on("end", () => {
        try {
          this.#route(req, res, Buffer.concat(chunks).toString(), new URL(req.url, "http://loopback"));
        } catch {
          this.#problem(res, PROBLEM.invalidArgument(500));
        }
      });
    });
    await new Promise((resolve) => this.#server.listen(0, "127.0.0.1", resolve));
    this.url = `http://127.0.0.1:${this.#server.address().port}`;
  }

  async stop() {
    if (this.#server === undefined) {
      return;
    }
    for (const stream of this.#streams) {
      stream.res.destroy();
    }
    this.#streams = [];
    this.#server.closeIdleConnections();
    await new Promise((resolve) => this.#server.close(resolve));
  }

  reset() {
    this.#groups = new Map();
    this.#subscriptions = new Map();
    this.staleNextSeek = false;
    this.refuseNextSeekWith = null;
  }

  // The one open stream the lane drives: the consumer holds one at a time
  // (`page.js:498-500` closes one before the reconnect).
  lastStream() {
    return this.#streams.at(-1);
  }

  // A rebalance while the caller holds an older version, so its next seek
  // fences (`dto.rs:622-631`).
  rebalance(subscriptionId) {
    this.#subscriptions.get(subscriptionId).topologyVersion += 1;
  }

  subscriptionVersion(subscriptionId) {
    return this.#subscriptions.get(subscriptionId).topologyVersion;
  }

  // The count a refusal probe reads to assert a refused JOIN created nothing.
  subscriptionCount() {
    return this.#subscriptions.size;
  }

  #route(req, res, body, url) {
    const path = url.pathname;
    if (req.method === "POST" && path === GROUPS) {
      return this.#createGroup(res, body);
    }
    if (req.method === "DELETE" && path.startsWith(`${GROUPS}/`)) {
      return this.#deleteGroup(res, decodeURIComponent(path.slice(GROUPS.length + 1)));
    }
    if (req.method === "POST" && path === SUBSCRIPTIONS) {
      return this.#join(res, body);
    }
    if (req.method === "GET" && path.startsWith(`${SUBSCRIPTIONS}/`)) {
      return this.#readSubscription(res, decodeURIComponent(path.slice(SUBSCRIPTIONS.length + 1)));
    }
    if (req.method === "POST" && path.startsWith(`${SUBSCRIPTIONS}/`)) {
      return this.#seek(res, path.slice(SUBSCRIPTIONS.length + 1), body);
    }
    if (req.method === "GET" && path === SSE) {
      return this.#stream(req, res, url.searchParams);
    }
    if (req.method === "GET" && path === TENANT_ACTIVITY) {
      // `reads.rs:40-47`: the count of the tenant's completed reports.
      return this.#json(res, 200, { completed_reports: 3 });
    }
    return this.#problem(res, PROBLEM.notFound);
  }

  // `consumer_groups.rs:21-45`: the handler parses `Bytes` itself, so any
  // serde error - malformed JSON, a missing `client_agent` or an unknown
  // field (`dto.rs:78-84`, `deny_unknown_fields`) - is a handler `400
  // InvalidBody`, not an extractor `422`. Deliberate: the fake does not
  // mirror the served `client_agent` validation (`validate.rs:266-273` -
  // printable ASCII, 256 bytes, the User-Agent grammar); it refuses only an
  // empty value. The page sends one constant (`broker-feed.js:31`), which
  // the served grammar admits, so the weaker check never differs for it.
  #createGroup(res, body) {
    let parsed;
    try {
      parsed = JSON.parse(body);
    } catch {
      return this.#problem(res, PROBLEM.invalidArgument(400));
    }
    if (
      typeof parsed !== "object" ||
      parsed === null ||
      Array.isArray(parsed) ||
      Object.keys(parsed).some((key) => key !== "client_agent" && key !== "description") ||
      typeof parsed.client_agent !== "string" ||
      parsed.client_agent.length === 0
    ) {
      return this.#problem(res, PROBLEM.invalidArgument(400));
    }
    const id = groupMinted(this.#groups.size + 1);
    // `ConsumerGroupDto`, `dto.rs:52-72`.
    this.#json(res, 201, {
      id,
      kind: "anonymous",
      tenant: TENANT,
      owner_principal: OWNER,
      description: parsed.description ?? null,
      created_at: CREATED_AT,
    });
    this.#groups.set(id, parsed);
  }

  // `routes/mod.rs:1194` registers the delete; `consumer_groups.rs:101-110`
  // parses the id (`106`), answers `204 NO CONTENT` for a registered group
  // and `404` otherwise.
  #deleteGroup(res, id) {
    if (!id.startsWith("gts.cf.core.events.consumer_group.v1~")) {
      return this.#problem(res, PROBLEM.invalidArgument(400));
    }
    if (!this.#groups.has(id)) {
      return this.#problem(res, PROBLEM.notFound);
    }
    res.statusCode = 204;
    res.end();
  }

  // `subscriptions.rs:82-109`: the JOIN. The request shape is
  // `JoinSubscriptionRequest` (`dto.rs:393-400`, `deny_unknown_fields`) over
  // `InterestDto` (`dto.rs:312-332`, `deny_unknown_fields`); `client_agent`
  // is validated at `subscriptions.rs:88`, the group must be registered.
  // Data errors (unknown or missing fields, a body that is not an object)
  // reach the handler only after axum's `Json` extractor refused them as
  // `422` (extractor rejections are not handler answers).
  // Deliberate: this fake is a test double for the page's request shapes, not
  // a served mirror. A removed `max_depth` interest field gets the
  // unknown-field `422` here, while the served handler answers it a `400`
  // naming the field (`dto.rs:320-324, 345-349`); the page never sends
  // `max_depth` (`InterestDto` reads it only to refuse it, `dto.rs:320-324`).
  #join(res, body) {
    let parsed;
    try {
      parsed = JSON.parse(body);
    } catch {
      return this.#problem(res, PROBLEM.invalidArgument(400));
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      return this.#problem(res, PROBLEM.invalidArgument(422));
    }
    if (
      Object.keys(parsed).some(
        (key) => !["consumer_group", "client_agent", "interests", "session_timeout"].includes(key),
      ) ||
      typeof parsed.consumer_group !== "string" ||
      typeof parsed.client_agent !== "string" ||
      !Array.isArray(parsed.interests)
    ) {
      return this.#problem(res, PROBLEM.invalidArgument(422));
    }
    // `types: []` selects nothing; a type-family pattern is spelled `...v1~*`.
    for (const interest of parsed.interests) {
      const allowed = [
        "topic",
        "subject_tenant",
        "ownership_filter",
        "barrier_mode",
        "types",
        "subject_types",
        "filter",
      ];
      if (
        typeof interest !== "object" ||
        interest === null ||
        Object.keys(interest).some((key) => !allowed.includes(key)) ||
        typeof interest.topic !== "string" ||
        !Array.isArray(interest.types)
      ) {
        return this.#problem(res, PROBLEM.invalidArgument(422));
      }
      // `OwnershipFilterDto` (`dto.rs:262-271`) on the api_dto snake_case
      // wire (`api_dto.rs:79`): optional, one of the three variants; an
      // unknown value is a data error, the extractor's 422.
      const ownershipFilters = ["only_mine", "entire_tenant", "tenant_subtree_included"];
      if (
        interest.ownership_filter !== undefined &&
        !ownershipFilters.includes(interest.ownership_filter)
      ) {
        return this.#problem(res, PROBLEM.invalidArgument(422));
      }
    }
    if (parsed.client_agent.length === 0) {
      return this.#problem(res, PROBLEM.invalidArgument(400));
    }
    if (!this.#groups.has(parsed.consumer_group)) {
      return this.#problem(res, PROBLEM.notFound);
    }
    const id = subscriptionMinted(this.#subscriptions.size + 1);
    const record = {
      topologyVersion: 1,
      assigned: [{ topic: TOPIC, partition: 0 }],
      clientAgent: parsed.client_agent,
      consumerGroup: parsed.consumer_group,
      interests: parsed.interests,
      // Deliberate: the delivery filter resolves the first interest's
      // `ownership_filter` only - the page sends one interest
      // (`broker-feed.js:142`); the served default is `only_mine`
      // (`dto.rs:318-319`).
      ownershipFilter: parsed.interests[0]?.ownership_filter ?? "only_mine",
    };
    this.#subscriptions.set(id, record);
    // `JoinSubscriptionResponseDto`, `dto.rs:497-506`; each interest echoes
    // `InterestResponseDto` (`dto.rs:420-431`) with its `unmatched_types`
    // (`dto.rs:483-492`), empty when every type matched, in the served
    // shapes: the wire `barrier_mode` (`domain/model.rs:183-188`),
    // `subject_types` only when the interest carries one (`dto.rs:427-429`)
    // and `filter` named with `null` while the fake resolves no filter
    // expression (`dto.rs:430`). The echo carries the request's
    // `ownership_filter`, the default `only_mine` when the request sent none.
    this.#json(res, 201, {
      id,
      consumer_group: record.consumerGroup,
      client_agent: record.clientAgent,
      interests: record.interests.map((interest) => ({
        topic: interest.topic,
        subject_tenant: TENANT,
        ownership_filter: interest.ownership_filter ?? "only_mine",
        barrier_mode: "respect",
        types: interest.types,
        ...(interest.subject_types?.length
          ? { subject_types: interest.subject_types }
          : {}),
        filter: null,
        unmatched_types: [],
      })),
      assigned: record.assigned,
      topology_version: record.topologyVersion,
      created_at: CREATED_AT,
    });
  }

  // `subscriptions.rs:147-154`: the subscription read the 412 path issues,
  // `SubscriptionDto` (`dto.rs:471-481`). Deliberate: the fake echoes the
  // interests it stored, not the served `InterestResponseDto` rows; the
  // page reads its own state, not the echo - only the answer's
  // `topology_version` and `assigned` reach it (`page.js:401-410`).
  #readSubscription(res, id) {
    const record = this.#subscriptions.get(id);
    if (record === undefined) {
      return this.#problem(res, PROBLEM.notFound);
    }
    this.#json(res, 200, {
      id,
      consumer_group: record.consumerGroup,
      client_agent: record.clientAgent,
      interests: record.interests,
      assigned: record.assigned,
      topology_version: record.topologyVersion,
      created_at: CREATED_AT,
    });
  }

  // `subscriptions.rs:171-229`: the seek. The path segment must be
  // `<subscription_id>:seek` - a bare id is split by
  // `parse_action_suffixed_id` (`action_suffix.rs:25-41`) and refused with
  // `400`; a malformed sentinel is `400 InvalidSeekValue` (`dto.rs:563-586`);
  // a seek for an unassigned partition is `409`
  // (`domain/delivery.rs:1639-1651`, the wire override named in
  // `api/rest/error.rs:4-10`); the `topology_version` fence is `412`
  // (`dto.rs:622-631`). Everything the
  // `Json` extractor refuses first - a `positions` array, a `{"Exact": n}`
  // value, unknown fields - is the extractor's `422`, not a handler answer.
  // The fake cannot see a repeated topic key: `JSON.parse` collapses it,
  // while the broker keeps pairs (`dto.rs:636-641`).
  #seek(res, rawId, body) {
    const suffix = ":seek";
    if (!rawId.endsWith(suffix) || !/^[0-9a-f-]{36}$/.test(rawId.slice(0, -suffix.length))) {
      return this.#problem(res, PROBLEM.invalidArgument(400));
    }
    const id = rawId.slice(0, -suffix.length);
    let parsed;
    try {
      parsed = JSON.parse(body);
    } catch {
      return this.#problem(res, PROBLEM.invalidArgument(400));
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      return this.#problem(res, PROBLEM.invalidArgument(422));
    }
    if (
      Object.keys(parsed).some((key) => key !== "topology_version" && key !== "positions") ||
      !Number.isInteger(parsed.topology_version) ||
      typeof parsed.positions !== "object" ||
      parsed.positions === null ||
      Array.isArray(parsed.positions)
    ) {
      return this.#problem(res, PROBLEM.invalidArgument(422));
    }
    const record = this.#subscriptions.get(id);
    if (record === undefined) {
      return this.#problem(res, PROBLEM.notFound);
    }
    if (this.staleNextSeek) {
      this.staleNextSeek = false;
      record.topologyVersion += 1;
    }
    if (parsed.topology_version !== record.topologyVersion) {
      return this.#problem(res, SEEK_STALE);
    }
    const resolved = {};
    for (const [topic, perPartition] of Object.entries(parsed.positions)) {
      if (!Array.isArray(perPartition)) {
        return this.#problem(res, PROBLEM.invalidArgument(422));
      }
      const values = [];
      for (const entry of perPartition) {
        // `PositionEntryDto` (`deny_unknown_fields`) with the untagged
        // `SeekValueDto`: a bare integer (`Exact`) or a string (`Sentinel`);
        // an object or a boolean matches neither arm, a non-integer is no
        // `i64` - all extractor `422`s.
        // The fake refuses `fallback` too, since the page never sends it (the
        // server accepts it).
        if (
          typeof entry !== "object" ||
          entry === null ||
          Array.isArray(entry) ||
          Object.keys(entry).some((key) => key !== "partition" && key !== "value") ||
          !Number.isInteger(entry.partition)
        ) {
          return this.#problem(res, PROBLEM.invalidArgument(422));
        }
        const value = entry.value;
        if (typeof value === "string") {
          if (value !== "earliest" && value !== "latest" && !value.startsWith("at:")) {
            return this.#problem(res, PROBLEM.invalidArgument(400));
          }
          values.push({ partition: entry.partition, value: 0 });
        } else if (Number.isInteger(value)) {
          values.push({ partition: entry.partition, value });
        } else {
          return this.#problem(res, PROBLEM.invalidArgument(422));
        }
        if (
          !record.assigned.some(
            (assigned) => assigned.topic === topic && assigned.partition === entry.partition,
          )
        ) {
          return this.#problem(res, SEEK_UNASSIGNED);
        }
      }
      resolved[topic] = values;
    }
    if (this.refuseNextSeekWith !== null) {
      const refusal = this.refuseNextSeekWith;
      this.refuseNextSeekWith = null;
      return this.#problem(res, refusal);
    }
    // `SeekResponse` (`dto.rs:666-681`): the resolved offsets, keyed by topic.
    this.#json(res, 200, { positions: resolved });
  }

  // `streaming.rs:117-126`: the SSE stream. `check_accept_sse`
  // (`streaming.rs:57-73`) answers `406` for an `Accept` that is neither
  // `text/event-stream` nor `*/*`; `parse_stream_query`
  // (`streaming.rs:28-33`) over `StreamQuery` (`dto.rs:91-97`,
  // `deny_unknown_fields`) answers `400` for any other query shape. Frames
  // are written the way `encode.rs:63-73` writes them: one `SseEvent` per
  // frame, named by the frame's kind, carrying only the event name and the
  // data - no SSE `id`. The fake cannot mirror the broker's backpressure or
  // its heartbeat cadence; frames are written when the scenario writes them.
  #stream(req, res, query) {
    const accept = req.headers.accept ?? "*/*";
    if (!accept.includes("*/*") && !accept.includes("text/event-stream")) {
      return this.#problem(res, PROBLEM.invalidArgument(406));
    }
    const keys = [...query.keys()];
    if (
      keys.length !== 1 ||
      keys[0] !== "subscription" ||
      !/^[0-9a-f-]{36}$/.test(query.get("subscription"))
    ) {
      return this.#problem(res, PROBLEM.invalidArgument(400));
    }
    const id = query.get("subscription");
    if (!this.#subscriptions.has(id)) {
      return this.#problem(res, PROBLEM.notFound);
    }
    res.writeHead(200, { "Content-Type": "text/event-stream" });
    const stream = { res, subscriptionId: id };
    this.#streams.push(stream);
    // The open stream starts with the assignment as a `topology` frame, as
    // the process tests read it (`next_frame` in
    // `testing/e2e/suites/event_broker_expense_reports/processes/broker_events.py`).
    this.topology(stream);
  }

  #sse(stream, kind, dto) {
    stream.res.write(`event: ${kind}\ndata: ${JSON.stringify(dto)}\n\n`);
  }

  // `FrameDto`, `dto.rs:160-199` (a JSON object with a top-level `kind`), and
  // `PositionDto`, `dto.rs:152-159`.
  topology(stream) {
    const record = this.#subscriptions.get(stream.subscriptionId);
    this.#sse(stream, "topology", {
      kind: "topology",
      topology_version: record.topologyVersion,
      assigned: record.assigned.map((assigned) => ({
        topic: assigned.topic,
        partition: assigned.partition,
        offset: 0,
        last_examined: 0,
      })),
    });
  }

  // `FrameDto::Heartbeat`, `dto.rs:170-173`: no position of any kind.
  heartbeat(stream) {
    this.#sse(stream, "heartbeat", { kind: "heartbeat", at: CREATED_AT });
  }

  // `FrameDto::Event` over `EventPayloadDto`, `dto.rs:111-128`. The
  // interest's filter decides (`domain/model.rs:217-223`): the fake's
  // events carry no `subject_owner`, and an unowned event never matches
  // `only_mine`; `entire_tenant` delivers every event of the tenant.
  event(stream, eventId, sequence) {
    const record = this.#subscriptions.get(stream.subscriptionId);
    if (record.ownershipFilter === "only_mine") {
      return;
    }
    this.#sse(stream, "event", {
      kind: "event",
      payload: {
        id: eventId,
        type: COMPLETED_TYPE,
        subject_tenant: TENANT,
        source: "/reports",
        subject: `report/${eventId}`,
        subject_type: "gts.fabrikam.finance.reports.report.v1~",
        occurred_at: CREATED_AT,
        data: {},
        partition: 0,
        sequence,
        sequence_time: CREATED_AT,
      },
    });
  }

  // `FrameDto::Control`, `dto.rs:184-199`.
  control(stream, code) {
    const record = this.#subscriptions.get(stream.subscriptionId);
    this.#sse(stream, "control", {
      kind: "control",
      code,
      positions: record.assigned.map((assigned) => ({
        topic: assigned.topic,
        partition: assigned.partition,
        offset: 0,
        last_examined: 0,
      })),
    });
  }

  end(stream) {
    stream.res.end();
  }

  // A drop mid-run: the socket goes away under the consumer's read.
  drop(stream) {
    stream.res.destroy();
  }

  #json(res, status, body) {
    res.writeHead(status, { "Content-Type": "application/json" });
    res.end(JSON.stringify(body));
  }

  #problem(res, problem) {
    this.#json(res, problem.status, problem);
  }
}

// ---------------------------------------------------------------------------
// The carrier: `page.js`'s broker-feed mapping against the fake
// ---------------------------------------------------------------------------

// `page.js:19-25`.
class BrokerStatus extends Error {
  constructor(status) {
    super(`the broker answered ${status}`);
    this.name = "BrokerStatus";
    this.status = status;
  }
}

// A signed-in session, as `doubles.test-support.js`'s `KeycloakDouble`: the
// bearer token, a fresh one per feed open (`auth.js:38-49`).
class Keycloak {
  issued = ["lane-token-1"];
  token = "lane-token-1";
  updates = [];

  async updateToken(minValidity) {
    this.updates.push(minValidity);
    if (minValidity === -1) {
      this.token = `lane-token-${this.issued.length + 1}`;
      this.issued.push(this.token);
    }
    return true;
  }
}

// The tick the lane waits on: one macrotask turn, so pending socket work runs
// between checks. Real wall-clock time enters only on a failure.
async function until(predicate) {
  const deadline = Date.now() + 2000;
  for (;;) {
    await new Promise((resolve) => setImmediate(resolve));
    if (predicate()) {
      return;
    }
    if (Date.now() > deadline) {
      throw new Error("the lane waited 2s for a condition that never held");
    }
  }
}

// Carries the feed the way `page.js:224-254, 367-502` does: the reducer's
// reads performed against the fake over real HTTP, the answers fed back as
// inputs, the checkpoints in a memory storage seam.
class Carrier {
  #fake;
  #storage;
  #key;
  #onWait;
  #checkpointsJson = null;
  #streamAbort = null;
  #stopped = false;
  #keycloak = new Keycloak();

  brokerState = initialState();
  // The activity view's count, the page's own arithmetic: seeded by the
  // refresh read (the page dispatches `count_answered` for it) and advanced
  // by the completed-count delta of every reduce, never counting an
  // unseeded delivery.
  activityCount = null;
  calls = [];
  frames = [];
  waits = [];
  refreshCounts = [];
  fireWait = () => {};
  pending = 0;

  constructor({ fake, storage, sub, onWait }) {
    this.#fake = fake;
    this.#storage = storage;
    this.#key = BROKER_KEY_PREFIX + sub;
    // The default is the page's own timer (`page.js:428-433`); the lane's
    // scenarios pass one they fire themselves, so no real backoff waits.
    this.#onWait =
      onWait ??
      ((ms, fire) => {
        setTimeout(fire, ms);
      });
  }

  start() {
    this.#dispatchBroker({ type: "start", stored: this.#readCheckpoints() });
  }

  // `page.js:153-160`: the feed stops and the stream is aborted; the stored
  // checkpoints stay.
  unload() {
    this.#stopped = true;
    this.#dispatchBroker({ type: "unload" });
    this.#streamAbort?.abort();
  }

  async quiesce() {
    await until(() => this.pending === 0);
  }

  async applied(predicate) {
    await until(predicate);
  }

  storedCheckpoints() {
    return this.#storage.get(this.#key) ?? null;
  }

  #dispatchBroker(input) {
    if (this.#stopped && input.type !== "unload") {
      return;
    }
    const completedBefore = this.brokerState.completedCount;
    const { state, reads } = reduce(this.brokerState, input);
    this.brokerState = state;
    // The broker state counts each completion this visit delivered, cap
    // included; its delta counts only the completions this reduce added.
    const delivered = state.completedCount - completedBefore;
    if (delivered > 0 && this.activityCount !== null) {
      this.activityCount += delivered;
    }
    this.#writeCheckpoints();
    for (const read of reads) {
      this.#run(read);
    }
  }

  // `page.js:203-222`, the validity filter included.
  #readCheckpoints() {
    const stored = this.#storage.get(this.#key);
    if (stored === undefined) {
      return null;
    }
    let rows;
    try {
      rows = JSON.parse(stored);
    } catch {
      return null;
    }
    const valid =
      Array.isArray(rows) &&
      rows.every(
        (row) =>
          typeof row.topic === "string" &&
          typeof row.partition === "number" &&
          typeof row.lastDelivered === "number",
      );
    return valid ? rows : null;
  }

  // `page.js:244-254`, the change guard included.
  #writeCheckpoints() {
    const rows = this.brokerState.checkpoints;
    if (rows.length === 0) {
      return;
    }
    const value = JSON.stringify(rows);
    if (value !== this.#checkpointsJson) {
      this.#storage.set(this.#key, value);
      this.#checkpointsJson = value;
    }
  }

  #run(read) {
    switch (read.kind) {
      case "create_group":
        this.#post(GROUPS, read.body).then(
          (body) => this.#dispatchBroker({ type: "group_created", groupId: body.id }),
          () => this.#dispatchBroker({ type: "group_create_failed" }),
        );
        return;
      case "join":
        this.#post(SUBSCRIPTIONS, read.body).then(
          (body) =>
            this.#dispatchBroker({
              type: "join_answered",
              id: body.id,
              topologyVersion: body.topology_version,
              assigned: body.assigned,
            }),
          () => this.#dispatchBroker({ type: "join_failed" }),
        );
        return;
      case "seek":
        this.#post(SEEK(read.subscriptionId), read.body).then(
          () => this.#dispatchBroker({ type: "seek_answered" }),
          (error) => {
            if (error instanceof BrokerStatus && error.status === 400) {
              this.#dispatchBroker({ type: "seek_refused" });
            } else if (error instanceof BrokerStatus && error.status === 412) {
              this.#dispatchBroker({ type: "seek_stale" });
            } else {
              this.#dispatchBroker({ type: "join_failed" });
            }
          },
        );
        return;
      case "read_subscription":
        this.#get(READ_SUBSCRIPTION(read.subscriptionId)).then(
          (body) =>
            this.#dispatchBroker({
              type: "subscription_read",
              topologyVersion: body.topology_version,
              assigned: body.assigned,
            }),
          () => this.#dispatchBroker({ type: "read_failed" }),
        );
        return;
      case "open_stream":
        this.#openStream(read);
        return;
      case "refresh_count":
        this.#get(TENANT_ACTIVITY).then(
          (body) => {
            this.refreshCounts.push(body.completed_reports);
            // The page dispatches `count_answered` for this read, which
            // seeds its activity count; the carrier mirrors that seed.
            this.activityCount = body.completed_reports;
          },
          () => {},
        );
        return;
      case "delete_group":
        // Best effort: not awaited, a failure is ignored (`page.js:422-427`).
        this.#delete(`${GROUPS}/${encodeURIComponent(read.groupId)}`).catch(() => {});
        return;
      case "wait":
        // The backoff's constant is the consumer's own (`feed.js:19`); the
        // lane records the arm and fires it itself, so no real wait happens.
        this.waits.push(read.ms);
        this.fireWait = () => this.#dispatchBroker({ type: "backoff_elapsed" });
        this.#onWait(read.ms, this.fireWait);
        return;
      default:
        throw new Error(`unknown read ${read.kind}`);
    }
  }

  // `page.js:461-502`.
  async #openStream({ subscriptionId }) {
    const abort = new AbortController();
    this.#streamAbort = abort;
    let answer;
    try {
      answer = await this.#authorized(
        STREAM(subscriptionId),
        { headers: { Accept: "text/event-stream" }, signal: abort.signal },
        { forFeed: true },
      );
    } catch {
      this.#dispatchBroker({ type: "stream_ended" });
      return;
    }
    if (answer.status !== 200) {
      this.#dispatchBroker({ type: "stream_ended" });
      return;
    }
    this.#dispatchBroker({ type: "stream_opened" });
    const reader = answer.body.getReader();
    const decoder = new TextDecoder();
    const parser = new SseParser();
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) {
          break;
        }
        for (const record of parser.push(decoder.decode(value, { stream: true }))) {
          this.frames.push(record);
          this.#dispatchBroker({ type: "frame", record });
        }
      }
    } catch {
      // A broken stream ends the feed like its lifetime does.
    }
    // Closes this request before the reconnect, so one stream is open at a
    // time (`page.js:498-500`).
    abort.abort();
    this.#dispatchBroker({ type: "stream_ended" });
  }

  // `auth.js:38-49`, with the fake's origin in front of the page-relative url.
  async #authorized(url, init = {}, { forFeed = false } = {}) {
    await this.#keycloak.updateToken(forFeed ? -1 : 30);
    this.calls.push({
      call: "fetch",
      method: init.method ?? "GET",
      url,
      headers: { ...init.headers, Authorization: `Bearer ${this.#keycloak.token}` },
      ...(init.body !== undefined ? { body: JSON.parse(init.body) } : {}),
    });
    this.pending += 1;
    try {
      return await fetch(`${this.#fake.url}${url}`, {
        ...init,
        headers: { ...init.headers, Authorization: `Bearer ${this.#keycloak.token}` },
      });
    } finally {
      this.pending -= 1;
    }
  }

  // `page.js:439-458`.
  async #post(url, body) {
    const answer = await this.#authorized(url, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    if (answer.status !== 200 && answer.status !== 201) {
      throw new BrokerStatus(answer.status);
    }
    return answer.json();
  }

  async #get(url) {
    const answer = await this.#authorized(url);
    if (answer.status !== 200) {
      throw new BrokerStatus(answer.status);
    }
    return answer.json();
  }

  async #delete(url) {
    const answer = await this.#authorized(url, { method: "DELETE" });
    if (answer.status !== 204) {
      throw new BrokerStatus(answer.status);
    }
    return null;
  }
}

// ---------------------------------------------------------------------------
// The lane
// ---------------------------------------------------------------------------

const fake = new BrokerFake();
const ALICE = "11000000-0000-4000-8000-000000000001";
const ALICE_KEY = `${BROKER_KEY_PREFIX}${ALICE}`;

// Carriers stay registered so every test leaves no live stream or backoff
// timer behind: `unload` aborts the stream and stops the feed.
const carriers = [];
async function startLane({ storage = new Map(), sub = ALICE, onWait } = {}) {
  if (fake.url === null) {
    await fake.start();
  }
  const carrier = new Carrier({ fake, storage, sub, onWait });
  carriers.push(carrier);
  carrier.start();
  await carrier.quiesce();
  await carrier.applied(() => carrier.frames.length >= 1);
  return { fake, carrier, storage };
}

beforeEach(() => {
  fake.reset();
});

afterEach(() => {
  for (const carrier of carriers.splice(0)) {
    carrier.unload();
  }
});

afterAll(async () => {
  await fake.stop();
});

// The first open's whole chain, from the reducer's reads to the stream.
const firstVisitCalls = () => [
  {
    call: "fetch",
    method: "POST",
    url: GROUPS,
    headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
    body: { client_agent: "expense-reports-browser" },
  },
  {
    call: "fetch",
    method: "POST",
    url: SUBSCRIPTIONS,
    headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
    body: {
      consumer_group: groupMinted(1),
      client_agent: "expense-reports-browser",
      interests: [{ topic: TOPIC, types: [COMPLETED_TYPE], ownership_filter: "entire_tenant" }],
    },
  },
  {
    call: "fetch",
    method: "POST",
    url: SEEK(subscriptionMinted(1)),
    headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
    body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: "latest" }] } },
  },
  {
    call: "fetch",
    method: "GET",
    url: STREAM(subscriptionMinted(1)),
    headers: { Accept: "text/event-stream", Authorization: "Bearer lane-token-2" },
  },
];

describe("the broker feed lane against a loopback fake of the broker", () => {
  test("a first visit joins, seeks latest on the :seek url and opens the stream, and heartbeat and topology frames leave the checkpoint untouched", async () => {
    const { fake, carrier } = await startLane();

    expect(carrier.calls).toStrictEqual(firstVisitCalls());
    expect(carrier.frames).toStrictEqual([
      {
        id: null,
        event: "topology",
        data: JSON.stringify({
          kind: "topology",
          topology_version: 1,
          assigned: [{ topic: TOPIC, partition: 0, offset: 0, last_examined: 0 }],
        }),
      },
    ]);
    expect(carrier.brokerState.checkpoints).toStrictEqual([]);
    expect(carrier.storedCheckpoints()).toBe(null);

    fake.heartbeat(fake.lastStream());
    await carrier.applied(() => carrier.frames.length === 2);
    expect(carrier.frames.at(-1)).toStrictEqual({
      id: null,
      event: "heartbeat",
      data: JSON.stringify({ kind: "heartbeat", at: CREATED_AT }),
    });
    expect(carrier.brokerState.checkpoints).toStrictEqual([]);
    expect(carrier.storedCheckpoints()).toBe(null);
  });

  test("a delivered completed event is parsed, advances the checkpoint to its sequence and refreshes the count once the replay catches up", async () => {
    fake.refuseNextSeekWith = SEEK_REFUSED;
    const { carrier } = await startLane({
      storage: new Map([
        [ALICE_KEY, JSON.stringify([{ topic: TOPIC, partition: 0, lastDelivered: 2 }])],
      ]),
    });

    // The stored position is refused once, so the open replays from earliest.
    expect(carrier.calls.filter((call) => call.url === SEEK(subscriptionMinted(1)))).toStrictEqual([
      {
        call: "fetch",
        method: "POST",
        url: SEEK(subscriptionMinted(1)),
        headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
        body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: 2 }] } },
      },
      {
        call: "fetch",
        method: "POST",
        url: SEEK(subscriptionMinted(1)),
        headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
        body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: "earliest" }] } },
      },
    ]);

    const stream = fake.lastStream();
    fake.event(stream, EVENT_1, 1);
    await carrier.applied(() => carrier.frames.length === 2);
    expect(carrier.refreshCounts).toStrictEqual([]);
    fake.event(stream, EVENT_2, 2);
    await carrier.applied(() => carrier.refreshCounts.length === 1);
    // The refresh seeds the activity count the way the page's count_answered
    // does; the delivered completions advance it from there.
    expect(carrier.activityCount).toBe(3);
    fake.event(stream, EVENT_3, 3);
    await carrier.applied(() => carrier.brokerState.checkpoints[0]?.lastDelivered === 3);

    expect(carrier.calls.filter((call) => call.url === TENANT_ACTIVITY)).toStrictEqual([
      {
        call: "fetch",
        method: "GET",
        url: TENANT_ACTIVITY,
        headers: { Authorization: "Bearer lane-token-2" },
      },
    ]);
    expect(carrier.refreshCounts).toStrictEqual([3]);
    expect(carrier.activityCount).toBe(4);
    expect(carrier.brokerState.completions.map((completion) => completion.event_id)).toStrictEqual([
      EVENT_3,
      EVENT_2,
      EVENT_1,
    ]);
    expect(carrier.brokerState.checkpoints).toStrictEqual([
      { topic: TOPIC, partition: 0, lastDelivered: 3 },
    ]);
    expect(carrier.storedCheckpoints()).toBe(
      JSON.stringify([{ topic: TOPIC, partition: 0, lastDelivered: 3 }]),
    );
  });

  test("an ownerless completed event reaches the browser under the page's entire_tenant interest", async () => {
    const { fake, carrier } = await startLane();

    // The completed event carries no `subject_owner`: under the page's
    // `entire_tenant` interest it is delivered, owned or not
    // (`domain/model.rs:222`).
    fake.event(fake.lastStream(), EVENT_1, 1);
    await carrier.applied(() => carrier.frames.length === 2);
    expect(carrier.frames.at(-1)).toStrictEqual({
      id: null,
      event: "event",
      data: JSON.stringify({
        kind: "event",
        payload: {
          id: EVENT_1,
          type: COMPLETED_TYPE,
          subject_tenant: TENANT,
          source: "/reports",
          subject: `report/${EVENT_1}`,
          subject_type: "gts.fabrikam.finance.reports.report.v1~",
          occurred_at: CREATED_AT,
          data: {},
          partition: 0,
          sequence: 1,
          sequence_time: CREATED_AT,
        },
      }),
    });
    expect(carrier.brokerState.checkpoints).toStrictEqual([
      { topic: TOPIC, partition: 0, lastDelivered: 1 },
    ]);
    expect(carrier.brokerState.completions).toStrictEqual([
      { event_id: EVENT_1, occurred_at: CREATED_AT },
    ]);
  });

  test("a second run seeks with the stored last-delivered offset as the bare Exact value on the :seek url", async () => {
    const { carrier } = await startLane({
      storage: new Map([
        [ALICE_KEY, JSON.stringify([{ topic: TOPIC, partition: 0, lastDelivered: 7 }])],
      ]),
    });

    expect(carrier.calls.filter((call) => call.url === SEEK(subscriptionMinted(1)))).toStrictEqual([
      {
        call: "fetch",
        method: "POST",
        url: SEEK(subscriptionMinted(1)),
        headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
        body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: 7 }] } },
      },
    ]);
  });

  test("a refused seek falls back to earliest exactly once and the replay then delivers frames", async () => {
    fake.refuseNextSeekWith = SEEK_REFUSED;
    const { carrier } = await startLane();

    expect(carrier.calls.filter((call) => call.url.startsWith(SUBSCRIPTIONS))).toStrictEqual([
      firstVisitCalls()[1],
      {
        call: "fetch",
        method: "POST",
        url: SEEK(subscriptionMinted(1)),
        headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
        body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: "latest" }] } },
      },
      {
        call: "fetch",
        method: "POST",
        url: SEEK(subscriptionMinted(1)),
        headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
        body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: "earliest" }] } },
      },
    ]);

    fake.event(fake.lastStream(), EVENT_1, 1);
    await carrier.applied(() => carrier.brokerState.checkpoints.length === 1);
    expect(carrier.brokerState.checkpoints).toStrictEqual([
      { topic: TOPIC, partition: 0, lastDelivered: 1 },
    ]);
    // The refused seek made the open replay from earliest, so the refresh
    // seeded the count at the stream open and the delivery advanced it.
    expect(carrier.activityCount).toBe(4);
  });

  test("a 409 unassigned-partition seek answer is a failed open that backs off and rejoins instead of replaying from earliest", async () => {
    const waits = [];
    const { fake: brokerFake, carrier } = await startLane({
      onWait: (ms, fire) => {
        waits.push(ms);
        carrier.fireWait = fire;
      },
    });
    brokerFake.drop(brokerFake.lastStream());
    await carrier.applied(() => carrier.waits.length === 1);
    brokerFake.refuseNextSeekWith = SEEK_UNASSIGNED;
    carrier.fireWait();
    await carrier.quiesce();

    // The shipped consumer maps any seek answer that is neither 400 nor 412
    // to `join_failed` (`page.js:390-397`): the open fails and the backoff is
    // armed again - no `earliest` re-seek and no new stream for the refused
    // subscription.
    await carrier.applied(() => carrier.waits.length === 2);
    expect(waits).toStrictEqual([FIRST_BACKOFF_MS, FIRST_BACKOFF_MS * 2]);
    expect(carrier.calls.filter((call) => call.url === SEEK(subscriptionMinted(2)))).toHaveLength(1);
    expect(carrier.calls.filter((call) => call.url === STREAM(subscriptionMinted(2)))).toHaveLength(
      0,
    );

    // The next backoff rejoins, and the seek - the refusal spent - opens the
    // stream again.
    carrier.fireWait();
    await carrier.quiesce();
    await carrier.applied(() => carrier.frames.length >= 2);
    expect(carrier.calls.at(-2)).toStrictEqual({
      call: "fetch",
      method: "POST",
      url: SEEK(subscriptionMinted(3)),
      headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-2" },
      body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: "latest" }] } },
    });
    expect(carrier.calls.at(-1)).toStrictEqual({
      call: "fetch",
      method: "GET",
      url: STREAM(subscriptionMinted(3)),
      headers: { Accept: "text/event-stream", Authorization: "Bearer lane-token-3" },
    });
  });

  test("a stale seek re-reads the subscription and re-seeks once with its fresh topology version", async () => {
    fake.staleNextSeek = true;
    const { carrier } = await startLane();

    const seeks = carrier.calls.filter((call) => call.url === SEEK(subscriptionMinted(1)));
    expect(seeks).toStrictEqual([
      {
        call: "fetch",
        method: "POST",
        url: SEEK(subscriptionMinted(1)),
        headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
        body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: "latest" }] } },
      },
      {
        call: "fetch",
        method: "POST",
        url: SEEK(subscriptionMinted(1)),
        headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-1" },
        body: { topology_version: 2, positions: { [TOPIC]: [{ partition: 0, value: "latest" }] } },
      },
    ]);
    expect(
      carrier.calls.filter((call) => call.url === READ_SUBSCRIPTION(subscriptionMinted(1))),
    ).toStrictEqual([
      {
        call: "fetch",
        method: "GET",
        url: READ_SUBSCRIPTION(subscriptionMinted(1)),
        headers: { Authorization: "Bearer lane-token-1" },
      },
    ]);
    expect(carrier.calls.indexOf(seeks[1])).toBeGreaterThan(
      carrier.calls.findIndex((call) => call.url === READ_SUBSCRIPTION(subscriptionMinted(1))),
    );
    expect(fake.subscriptionVersion(subscriptionMinted(1))).toBe(2);
  });

  test("a dropped stream reconnects after the consumer's own first backoff, re-joining and seeking from the delivered offset", async () => {
    const waits = [];
    const { fake, carrier } = await startLane({
      onWait: (ms, fire) => {
        waits.push(ms);
        carrier.fireWait = fire;
      },
    });
    const stream = fake.lastStream();
    fake.event(stream, EVENT_1, 5);
    await carrier.applied(() => carrier.brokerState.checkpoints[0]?.lastDelivered === 5);
    // No refresh ran on this open, so the count was never seeded and the
    // delivered completion does not invent a number.
    expect(carrier.activityCount).toBe(null);

    fake.drop(stream);
    await carrier.applied(() => carrier.waits.length === 1);
    expect(waits).toStrictEqual([FIRST_BACKOFF_MS]);

    carrier.fireWait();
    await carrier.quiesce();

    // The re-JOIN reuses the visit's group; the fresh seek resumes from what
    // the last open delivered, as a bare Exact value on the new subscription.
    expect(carrier.calls.at(-3)).toStrictEqual({
      call: "fetch",
      method: "POST",
      url: SUBSCRIPTIONS,
      headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-2" },
      body: {
        consumer_group: groupMinted(1),
        client_agent: "expense-reports-browser",
        interests: [{ topic: TOPIC, types: [COMPLETED_TYPE], ownership_filter: "entire_tenant" }],
      },
    });
    expect(carrier.calls.at(-2)).toStrictEqual({
      call: "fetch",
      method: "POST",
      url: SEEK(subscriptionMinted(2)),
      headers: { "Content-Type": "application/json", Authorization: "Bearer lane-token-2" },
      body: { topology_version: 1, positions: { [TOPIC]: [{ partition: 0, value: 5 }] } },
    });
    expect(carrier.calls.at(-1)).toStrictEqual({
      call: "fetch",
      method: "GET",
      url: STREAM(subscriptionMinted(2)),
      headers: { Accept: "text/event-stream", Authorization: "Bearer lane-token-3" },
    });
  });

  test("unloading deletes the created group by id and leaves the checkpoint stored for the next run", async () => {
    const { fake, carrier } = await startLane();
    fake.event(fake.lastStream(), EVENT_1, 4);
    await carrier.applied(() => carrier.brokerState.checkpoints[0]?.lastDelivered === 4);

    carrier.unload();
    await carrier.quiesce();

    expect(carrier.calls.at(-1)).toStrictEqual({
      call: "fetch",
      method: "DELETE",
      url: `${GROUPS}/${encodeURIComponent(groupMinted(1))}`,
      headers: { Authorization: "Bearer lane-token-2" },
    });
    expect(carrier.storedCheckpoints()).toBe(
      JSON.stringify([{ topic: TOPIC, partition: 0, lastDelivered: 4 }]),
    );
  });
});

// ---------------------------------------------------------------------------
// The fake refuses what the broker refuses
// ---------------------------------------------------------------------------

describe("the loopback fake is not more permissive than the served endpoints", () => {
  const post = async (url, body, headers = { "Content-Type": "application/json" }) =>
    fetch(`${fake.url}${url}`, {
      method: "POST",
      headers,
      body: typeof body === "string" ? body : JSON.stringify(body),
    });

  test("a seek on a bare id without the :seek suffix is refused with the served 400", async () => {
    const { carrier } = await startLane();

    const answer = await post(READ_SUBSCRIPTION(subscriptionMinted(1)), {
      topology_version: 1,
      positions: { [TOPIC]: [{ partition: 0, value: 1 }] },
    });

    expect(answer.status).toBe(400);
    expect(await answer.json()).toStrictEqual(SEEK_REFUSED);
    // The consumer's own seek carries the suffix; nothing else was posted.
    expect(carrier.calls.filter((call) => call.method === "POST").map((call) => call.url)).toStrictEqual([
      GROUPS,
      SUBSCRIPTIONS,
      SEEK(subscriptionMinted(1)),
    ]);
  });

  test("a seek whose positions is an array or whose value matches no untagged arm is refused with the extractor's 422, a malformed value with the handler's 400", async () => {
    await startLane();

    const arrayBody = await post(SEEK(subscriptionMinted(1)), {
      topology_version: 1,
      positions: [{ topic: TOPIC, partition: 0, value: 1 }],
    });
    expect(arrayBody.status).toBe(422);
    expect(await arrayBody.json()).toStrictEqual(PROBLEM.invalidArgument(422));

    const taggedValue = await post(SEEK(subscriptionMinted(1)), {
      topology_version: 1,
      positions: { [TOPIC]: [{ partition: 0, value: { Exact: 3 } }] },
    });
    expect(taggedValue.status).toBe(422);
    expect(await taggedValue.json()).toStrictEqual(PROBLEM.invalidArgument(422));

    const badSentinel = await post(SEEK(subscriptionMinted(1)), {
      topology_version: 1,
      positions: { [TOPIC]: [{ partition: 0, value: "nope" }] },
    });
    expect(badSentinel.status).toBe(400);
    expect(await badSentinel.json()).toStrictEqual(PROBLEM.invalidArgument(400));
  });

  test("a seek on an unassigned partition is refused with the served 409", async () => {
    await startLane();

    const unassigned = await post(SEEK(subscriptionMinted(1)), {
      topology_version: 1,
      positions: { [TOPIC]: [{ partition: 3, value: 1 }] },
    });
    expect(unassigned.status).toBe(409);
    expect(await unassigned.json()).toStrictEqual(SEEK_UNASSIGNED);
  });

  test("a seek past the subscription's topology version is refused with the served 412", async () => {
    await startLane();
    fake.rebalance(subscriptionMinted(1));

    const answer = await post(SEEK(subscriptionMinted(1)), {
      topology_version: 1,
      positions: { [TOPIC]: [{ partition: 0, value: 1 }] },
    });

    expect(answer.status).toBe(412);
    expect(await answer.json()).toStrictEqual(SEEK_STALE);
  });

  test("a join with an unknown or missing field or filter value is refused with the extractor's 422, an unknown group with 404", async () => {
    await startLane();

    const unknownField = await post(SUBSCRIPTIONS, {
      consumer_group: groupMinted(1),
      client_agent: "expense-reports-browser",
      interests: [{ topic: TOPIC, types: [COMPLETED_TYPE] }],
      collect: 5,
    });
    expect(unknownField.status).toBe(422);
    expect(await unknownField.json()).toStrictEqual(PROBLEM.invalidArgument(422));

    const missingAgent = await post(SUBSCRIPTIONS, {
      consumer_group: groupMinted(1),
      interests: [{ topic: TOPIC, types: [COMPLETED_TYPE] }],
    });
    expect(missingAgent.status).toBe(422);
    expect(await missingAgent.json()).toStrictEqual(PROBLEM.invalidArgument(422));

    const unknownGroup = await post(SUBSCRIPTIONS, {
      consumer_group: groupMinted(9),
      client_agent: "expense-reports-browser",
      interests: [{ topic: TOPIC, types: [COMPLETED_TYPE] }],
    });
    expect(unknownGroup.status).toBe(404);
    expect(await unknownGroup.json()).toStrictEqual(PROBLEM.notFound);

    // The ownership-filter wire is snake_case (`api_dto.rs:79`): the enum's
    // Rust spelling is an unknown variant, refused like any other.
    const subscriptionsBefore = fake.subscriptionCount();
    const unknownFilter = await post(SUBSCRIPTIONS, {
      consumer_group: groupMinted(1),
      client_agent: "expense-reports-browser",
      interests: [{ topic: TOPIC, types: [COMPLETED_TYPE], ownership_filter: "OnlyMine" }],
    });
    expect(unknownFilter.status).toBe(422);
    expect(await unknownFilter.json()).toStrictEqual(PROBLEM.invalidArgument(422));
    // A refused JOIN creates nothing, as the served handler validates before
    // it creates (`subscriptions.rs:88-102`).
    expect(fake.subscriptionCount()).toBe(subscriptionsBefore);
  });

  test("a join echoes the request's ownership_filter and the default only_mine delivers an ownerless event to no one", async () => {
    await startLane();

    // An absent filter is the served default `only_mine`
    // (`dto.rs:318-319`): the echo resolves it, it is not a fixed one. The
    // rows are the served `InterestResponseDto` wire (`dto.rs:420-431`): the
    // snake_case `barrier_mode` (`domain/model.rs:183-188`), `subject_types`
    // echoed only when the interest carries one (`dto.rs:427-429`) and
    // `filter` named with `null` (`dto.rs:430`).
    const defaulted = await post(SUBSCRIPTIONS, {
      consumer_group: groupMinted(1),
      client_agent: "expense-reports-browser",
      interests: [{ topic: TOPIC, types: [COMPLETED_TYPE] }],
    });
    expect(defaulted.status).toBe(201);
    expect((await defaulted.json()).interests).toStrictEqual([
      {
        topic: TOPIC,
        subject_tenant: TENANT,
        ownership_filter: "only_mine",
        barrier_mode: "respect",
        types: [COMPLETED_TYPE],
        unmatched_types: [],
        filter: null,
      },
    ]);

    // The echo carries what was sent; `tenant_subtree_included` is the
    // third served variant (`dto.rs:262-271`), and a set `subject_types`
    // selector is echoed (`dto.rs:427-429`).
    const subtree = await post(SUBSCRIPTIONS, {
      consumer_group: groupMinted(1),
      client_agent: "expense-reports-browser",
      interests: [
        {
          topic: TOPIC,
          types: [COMPLETED_TYPE],
          ownership_filter: "tenant_subtree_included",
          subject_types: ["gts.fabrikam.finance.reports.report.v1~*"],
        },
      ],
    });
    expect(subtree.status).toBe(201);
    expect((await subtree.json()).interests).toStrictEqual([
      {
        topic: TOPIC,
        subject_tenant: TENANT,
        ownership_filter: "tenant_subtree_included",
        barrier_mode: "respect",
        types: [COMPLETED_TYPE],
        subject_types: ["gts.fabrikam.finance.reports.report.v1~*"],
        filter: null,
        unmatched_types: [],
      },
    ]);

    // The narrowing itself: the fake's events carry no `subject_owner`, and
    // an unowned event never matches `only_mine` (`domain/model.rs:217-223`).
    const answer = await fetch(`${fake.url}${STREAM(subscriptionMinted(2))}`, {
      headers: { Accept: "text/event-stream" },
    });
    expect(answer.status).toBe(200);
    fake.event(fake.lastStream(), EVENT_1, 1);
    fake.end(fake.lastStream());
    const records = new SseParser().push(await answer.text());
    expect(records.map((record) => [record.id, record.event])).toStrictEqual([[null, "topology"]]);
  });

  test("a group create the bytes handler cannot parse is refused with the handler's 400, an unknown group delete with 404", async () => {
    await startLane();

    const unknownField = await post(GROUPS, { client_agent: "expense-reports-browser", kind: "named" });
    expect(unknownField.status).toBe(400);
    expect(await unknownField.json()).toStrictEqual(PROBLEM.invalidArgument(400));

    const missingAgent = await post(GROUPS, { description: "no agent" });
    expect(missingAgent.status).toBe(400);
    expect(await missingAgent.json()).toStrictEqual(PROBLEM.invalidArgument(400));

    const malformed = await post(GROUPS, "{not json");
    expect(malformed.status).toBe(400);
    expect(await malformed.json()).toStrictEqual(PROBLEM.invalidArgument(400));

    const unknownDelete = await fetch(`${fake.url}${GROUPS}/${encodeURIComponent(groupMinted(9))}`, {
      method: "DELETE",
    });
    expect(unknownDelete.status).toBe(404);
    expect(await unknownDelete.json()).toStrictEqual(PROBLEM.notFound);
  });

  test("the stream requires the served Accept and query shape, and a frame carries no SSE id", async () => {
    await startLane();

    const wrongAccept = await fetch(`${fake.url}${STREAM(subscriptionMinted(1))}`, {
      headers: { Accept: "application/json" },
    });
    expect(wrongAccept.status).toBe(406);
    expect(await wrongAccept.json()).toStrictEqual(PROBLEM.invalidArgument(406));

    const extraQuery = await fetch(`${fake.url}${STREAM(subscriptionMinted(1))}&timeout=30`);
    expect(extraQuery.status).toBe(400);
    expect(await extraQuery.json()).toStrictEqual(PROBLEM.invalidArgument(400));

    const unknownSubscription = await fetch(`${fake.url}${STREAM(subscriptionMinted(9))}`, {
      headers: { Accept: "text/event-stream" },
    });
    expect(unknownSubscription.status).toBe(404);

    // The open stream's frames carry no SSE `id` (`encode.rs:63-73`): the
    // parser's record keeps `id: null` for every frame kind.
    const answer = await fetch(`${fake.url}${STREAM(subscriptionMinted(1))}`, {
      headers: { Accept: "text/event-stream" },
    });
    expect(answer.status).toBe(200);
    expect(answer.headers.get("content-type")).toBe("text/event-stream");
    const stream = fake.lastStream();
    fake.heartbeat(stream);
    fake.end(stream);
    const text = await answer.text();
    const records = new SseParser().push(text);
    expect(records.map((record) => [record.id, record.event])).toStrictEqual([
      [null, "topology"],
      [null, "heartbeat"],
    ]);
  });
});
