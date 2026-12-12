import { FIRST_BACKOFF_MS, MAX_BACKOFF_MS } from "./feed.js";

// Every decision the page makes about its direct broker feed, as a pure
// reducer: `reduce(state, input)` gives the next state and the reads the page
// must start now. The page carries the reads out against the broker's REST
// surface (through the edge's `/event-broker/` prefix) and feeds each answer
// back as an input.
//
// The feed of one browser visit is one broker consumer of its own: an
// anonymous consumer group created per visit, a subscription filtered to the
// Completed type, a SEEK to the stored position, then the broker's SSE
// stream. The frames carry no SSE `id`, so the checkpoint is tracked from the
// frames themselves.
//
// Reads: `{kind: "create_group", body}`, `{kind: "join", groupId, body}`,
// `{kind: "seek", subscriptionId, body}`, `{kind: "read_subscription",
// subscriptionId}`, `{kind: "open_stream", subscriptionId}`,
// `{kind: "refresh_count"}`, `{kind: "delete_group", groupId}` and
// `{kind: "wait", ms}` (answered by `backoff_elapsed`).
//
// Inputs: `start {stored}` (the checkpoint rows stored for this user, or
// null), `group_created {groupId}`, `group_create_failed`,
// `join_answered {id, topologyVersion, assigned}`, `join_failed`,
// `seek_answered`, `seek_refused`, `seek_stale`,
// `subscription_read {topologyVersion, assigned}`, `read_failed`,
// `stream_opened`, `stream_ended`, `frame {record}` (from `SseParser`),
// `backoff_elapsed`, `unload`.

export const TOPIC = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
export const COMPLETED_TYPE = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~";
const CLIENT_AGENT = "expense-reports-browser";
// The completions shown in the page's section, newest first.
export const COMPLETIONS_SHOWN = 20;

export function initialState() {
  return {
    groupId: null,
    subscriptionId: null,
    topologyVersion: null,
    assigned: [],
    phase: "idle",
    // The checkpoint rows, one per `(topic, partition)`: the last delivered
    // offset, sent to the SEEK unchanged (`Exact` means "already processed").
    checkpoints: [],
    // A refused seek replays from earliest; the count refreshes once the
    // replay has delivered the last stored event.
    replaying: false,
    replayThrough: [],
    countRefreshed: false,
    // The highest sequence delivered this open, per `(topic, partition)`.
    delivered: {},
    completions: [],
    // Every distinct completion this open delivered, the shown cap
    // included: the page's activity count advances by this counter's
    // delta, which the capped list's length cannot give it.
    completedCount: 0,
    // One earliest fallback and one stale-topology re-seek per open.
    fallbackUsed: false,
    seekRetried: false,
    backoff: { pending: false, nextMs: FIRST_BACKOFF_MS },
    // True from the first stream-open answer on, never cleared: the page's
    // connection indicator tells a feed that has been live once from one
    // still waiting for its first open.
    everConnected: false,
  };
}

// The checkpoint rows the page stores for its user.
export function checkpoint(state) {
  return state.checkpoints;
}

export function reduce(state, input) {
  const step = new Step(structuredClone(state));
  step.apply(input);
  return { state: step.state, reads: step.reads };
}

// One reducer step: mutates its own copy of the state and collects reads.
class Step {
  constructor(state) {
    this.state = state;
    this.reads = [];
  }

  apply(input) {
    if (this.state.phase === "stopped") {
      return;
    }
    switch (input.type) {
      case "start":
        return this.#start(input.stored);
      case "group_created":
        return this.#groupCreated(input.groupId);
      case "group_create_failed":
      case "join_failed":
      case "read_failed":
      case "stream_ended":
        return this.#reconnect();
      case "join_answered":
        return this.#joinAnswered(input.id, input.topologyVersion, input.assigned);
      case "seek_answered":
        return this.#seekAnswered();
      case "seek_refused":
        return this.#seekRefused();
      case "seek_stale":
        return this.#seekStale();
      case "subscription_read":
        return this.#subscriptionRead(input.topologyVersion, input.assigned);
      case "stream_opened":
        return this.#streamOpened();
      case "frame":
        return this.#frame(input.record);
      case "backoff_elapsed":
        return this.#backoffElapsed();
      case "unload":
        return this.#unload();
      default:
        throw new Error(`unknown input ${input.type}`);
    }
  }

  #start(stored) {
    this.state.checkpoints = stored ?? [];
    this.state.phase = "grouping";
    this.reads.push({ kind: "create_group", body: { client_agent: CLIENT_AGENT } });
  }

  #groupCreated(groupId) {
    this.state.groupId = groupId;
    this.#join();
  }

  // Every (re)connect joins first: a new JOIN may reassign partitions, and
  // the SEEK fences on the fresh `topology_version`.
  #join() {
    this.state.phase = "joining";
    this.state.fallbackUsed = false;
    this.state.seekRetried = false;
    this.reads.push({
      kind: "join",
      groupId: this.state.groupId,
      body: {
        consumer_group: this.state.groupId,
        client_agent: CLIENT_AGENT,
        interests: [{ topic: TOPIC, types: [COMPLETED_TYPE], ownership_filter: "entire_tenant" }],
      },
    });
  }

  #joinAnswered(id, topologyVersion, assigned) {
    this.state.subscriptionId = id;
    this.state.topologyVersion = topologyVersion;
    this.state.assigned = assigned;
    this.#seek(assigned, null);
  }

  // One entry per assigned partition: the stored last delivered offset as a
  // bare number (`Exact`), or `latest` without one, so a first visit starts
  // at now - the count comes from the api, not from replay.
  #seek(entries, forcedValue) {
    this.state.phase = "seeking";
    const positions = {};
    for (const { topic, partition } of entries) {
      const value =
        forcedValue ?? this.#storedValue(topic, partition);
      (positions[topic] ??= []).push({ partition, value });
    }
    this.reads.push({
      kind: "seek",
      subscriptionId: this.state.subscriptionId,
      body: { topology_version: this.state.topologyVersion, positions },
    });
  }

  #storedValue(topic, partition) {
    const row = this.state.checkpoints.find(
      (candidate) => candidate.topic === topic && candidate.partition === partition,
    );
    return row === undefined ? "latest" : row.lastDelivered;
  }

  #seekAnswered() {
    this.state.phase = "opening";
    this.reads.push({ kind: "open_stream", subscriptionId: this.state.subscriptionId });
  }

  // The broker refused the position: one fallback per open re-seeks the
  // partitions to `earliest` and replays; a second refusal is a failed open.
  #seekRefused() {
    if (this.state.fallbackUsed) {
      return this.#reconnect();
    }
    this.state.fallbackUsed = true;
    this.state.replaying = true;
    this.#seek(this.state.assigned, "earliest");
  }

  // A stale `topology_version` (412): re-read the subscription and re-seek
  // with its fresh version, once.
  #seekStale() {
    if (this.state.seekRetried) {
      return this.#reconnect();
    }
    this.state.seekRetried = true;
    this.reads.push({ kind: "read_subscription", subscriptionId: this.state.subscriptionId });
  }

  #subscriptionRead(topologyVersion, assigned) {
    this.state.topologyVersion = topologyVersion;
    this.state.assigned = assigned;
    this.#seek(assigned, null);
  }

  #streamOpened() {
    this.state.phase = "open";
    this.state.everConnected = true;
    this.state.delivered = {};
    // A replay re-delivers completions the shown list no longer holds, so
    // the counter restarts per open; the replay's count refresh re-seeds
    // the page's count, which absorbs the replay's own deliveries.
    this.state.completedCount = 0;
    this.state.backoff.nextMs = FIRST_BACKOFF_MS;
    if (this.state.replaying) {
      this.state.replayThrough = structuredClone(this.state.checkpoints);
      this.state.countRefreshed = false;
      this.#refreshWhenCaughtUp();
    }
  }

  // The frames carry no SSE `id` and no position of their own kind: an event
  // frame's position is in its payload (`partition`, `sequence`), a
  // heartbeat carries none, and the topology and control frames carry
  // `PositionDto`. Only event frames advance the checkpoint, to the last
  // delivered sequence per `(topic, partition)`; the topic comes from the
  // feed's single interest.
  #frame(record) {
    if (this.state.phase !== "open" || record.event !== "event") {
      return;
    }
    let data;
    try {
      data = JSON.parse(record.data);
    } catch {
      return;
    }
    const payload = data.payload;
    const partition = payload?.partition;
    const sequence = payload?.sequence;
    if (typeof partition !== "number" || typeof sequence !== "number") {
      return;
    }
    this.#deliver(TOPIC, partition, sequence, payload);
    this.#refreshWhenCaughtUp();
  }

  #deliver(topic, partition, sequence, payload) {
    const seen = this.state.delivered[topic] ?? {};
    const highest = seen[partition];
    this.state.delivered[topic] = { ...seen, [partition]: Math.max(highest ?? sequence, sequence) };
    const row = this.state.checkpoints.find(
      (candidate) => candidate.topic === topic && candidate.partition === partition,
    );
    if (row === undefined) {
      this.state.checkpoints.push({ topic, partition, lastDelivered: sequence });
    } else if (sequence > row.lastDelivered) {
      row.lastDelivered = sequence;
    }
    const eventId = payload.id;
    if (
      typeof eventId === "string" &&
      !this.state.completions.some((completion) => completion.event_id === eventId)
    ) {
      // Counted before the cap slices the list, so the counter keeps
      // advancing past `COMPLETIONS_SHOWN`.
      this.state.completedCount += 1;
      this.state.completions.unshift({
        event_id: eventId,
        occurred_at: payload.occurred_at,
      });
      this.state.completions = this.state.completions.slice(0, COMPLETIONS_SHOWN);
    }
  }

  // A replaying open refreshes the tenant's completion count once its
  // delivery has reached the last stored event; one refresh per replay, no
  // polling.
  #refreshWhenCaughtUp() {
    if (!this.state.replaying || this.state.countRefreshed) {
      return;
    }
    const caughtUp = this.state.replayThrough.every(
      (row) => (this.state.delivered[row.topic]?.[row.partition] ?? -1) >= row.lastDelivered,
    );
    if (caughtUp) {
      this.state.countRefreshed = true;
      this.reads.push({ kind: "refresh_count" });
    }
  }

  // A drop, a failed open or a failed read: back off, then join again.
  #reconnect() {
    this.state.phase = "waiting";
    this.state.replaying = false;
    this.state.backoff.pending = true;
    this.reads.push({ kind: "wait", ms: this.state.backoff.nextMs });
    this.state.backoff.nextMs = Math.min(this.state.backoff.nextMs * 2, MAX_BACKOFF_MS);
  }

  #backoffElapsed() {
    this.state.backoff.pending = false;
    if (this.state.groupId === null) {
      this.state.phase = "grouping";
      this.reads.push({ kind: "create_group", body: { client_agent: CLIENT_AGENT } });
    } else {
      this.#join();
    }
  }

  // The page is going away: the group delete is best effort and unawaited -
  // a failed delete is ignored, the group ages out with retention.
  #unload() {
    this.state.phase = "stopped";
    if (this.state.groupId !== null) {
      this.reads.push({ kind: "delete_group", groupId: this.state.groupId });
    }
  }
}
