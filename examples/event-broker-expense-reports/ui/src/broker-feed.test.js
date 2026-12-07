import { describe, expect, test } from "vitest";
import {
  COMPLETED_TYPE,
  TOPIC,
  checkpoint,
  initialState,
  reduce,
} from "./broker-feed.js";

const GROUP_ID = "gts.cf.core.events.consumer_group.v1~11000000-0000-4000-8000-000000000001";
const SUBSCRIPTION_ID = "55000000-0000-4000-8000-000000000001";
const eventId = (n) => `31000000-0000-4000-8000-${String(n).padStart(12, "0")}`;

// A start with the checkpoint rows the page read from storage; null is a
// first visit.
const start = (stored) => ({ type: "start", stored });
const groupCreated = { type: "group_created", groupId: GROUP_ID };
const joined = (assigned) => ({
  type: "join_answered",
  id: SUBSCRIPTION_ID,
  topologyVersion: 1,
  assigned,
});
const seekAnswered = { type: "seek_answered" };
const seekRefused = { type: "seek_refused" };
const seekStale = { type: "seek_stale" };
const streamOpened = { type: "stream_opened" };
const streamEnded = { type: "stream_ended" };
const backoffElapsed = { type: "backoff_elapsed" };
const unload = { type: "unload" };

// One delivered Completed event. The frame carries no SSE id; the position
// comes from the payload fields.
const eventFrameWithId = (eventId, partition, sequence) => ({
  type: "frame",
  record: {
    id: null,
    event: "event",
    data: JSON.stringify({
      kind: "event",
      payload: {
        id: eventId,
        type: COMPLETED_TYPE,
        partition,
        sequence,
        occurred_at: "2026-12-03T10:00:00Z",
        data: {},
      },
    }),
  },
});
const eventFrame = (partition, sequence) => eventFrameWithId(eventId(1), partition, sequence);
const heartbeatFrame = {
  type: "frame",
  record: {
    id: null,
    event: "heartbeat",
    data: JSON.stringify({ kind: "heartbeat", at: "2026-12-03T10:00:00Z" }),
  },
};
const topologyFrame = {
  type: "frame",
  record: {
    id: null,
    event: "topology",
    data: JSON.stringify({
      kind: "topology",
      topology_version: 2,
      assigned: [{ topic: TOPIC, partition: 0, offset: 9, last_examined: 9 }],
    }),
  },
};
const controlFrame = {
  type: "frame",
  record: {
    id: null,
    event: "control",
    data: JSON.stringify({
      kind: "control",
      code: "progress",
      positions: [{ topic: TOPIC, partition: 0, offset: 9, last_examined: 9 }],
    }),
  },
};

// Feeds the inputs in order; returns the last state and every read they asked for.
function run(state, ...inputs) {
  const reads = [];
  for (const input of inputs) {
    const step = reduce(state, input);
    state = step.state;
    reads.push(...step.reads);
  }
  return { state, reads };
}

describe("reduce", () => {
  test("a visit creates its own consumer group and joins it filtered to the completed type", () => {
    const started = run(initialState(), start(null));
    expect(started.reads).toStrictEqual([
      {
        kind: "create_group",
        body: { client_agent: "expense-reports-browser" },
      },
    ]);

    const joining = run(started.state, groupCreated);
    expect(joining.reads).toStrictEqual([
      {
        kind: "join",
        groupId: GROUP_ID,
        body: {
          consumer_group: GROUP_ID,
          client_agent: "expense-reports-browser",
          interests: [{ topic: TOPIC, types: [COMPLETED_TYPE], ownership_filter: "entire_tenant" }],
        },
      },
    ]);
  });

  // The ids the broker serves carry the `gts.` prefix (the Rust `gts_id!`
  // macro adds it); a JOIN without it is refused with 400 on `topic`.
  test("the join body names the served GTS instance ids", () => {
    const { reads } = run(initialState(), start(null), groupCreated);
    expect(reads).toStrictEqual([
      {
        kind: "create_group",
        body: { client_agent: "expense-reports-browser" },
      },
      {
        kind: "join",
        groupId: GROUP_ID,
        body: {
          consumer_group: GROUP_ID,
          client_agent: "expense-reports-browser",
          interests: [
            {
              topic: "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
              types: ["gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"],
              ownership_filter: "entire_tenant",
            },
          ],
        },
      },
    ]);
  });

  test("a first visit seeks every assigned partition to latest and starts from now", () => {
    const { reads } = run(
      initialState(),
      start(null),
      groupCreated,
      joined([
        { topic: TOPIC, partition: 0 },
        { topic: TOPIC, partition: 2 },
      ]),
    );
    expect(reads).toStrictEqual([
      {
        kind: "create_group",
        body: { client_agent: "expense-reports-browser" },
      },
      {
        kind: "join",
        groupId: GROUP_ID,
        body: {
          consumer_group: GROUP_ID,
          client_agent: "expense-reports-browser",
          interests: [{ topic: TOPIC, types: [COMPLETED_TYPE], ownership_filter: "entire_tenant" }],
        },
      },
      {
        kind: "seek",
        subscriptionId: SUBSCRIPTION_ID,
        body: {
          topology_version: 1,
          positions: {
            [TOPIC]: [
              { partition: 0, value: "latest" },
              { partition: 2, value: "latest" },
            ],
          },
        },
      },
    ]);
  });

  // The SSE frames' positions carry the served (prefixed) topic id, so the
  // SEEK's object key and the stored checkpoint keys must be the same id.
  test("the seek body keys the positions by the served topic id", () => {
    const { reads } = run(
      initialState(),
      start(null),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
    );
    const seek = reads.find((read) => read.kind === "seek");
    expect(seek).toStrictEqual({
      kind: "seek",
      subscriptionId: SUBSCRIPTION_ID,
      body: {
        topology_version: 1,
        positions: {
          "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1": [
            { partition: 0, value: "latest" },
          ],
        },
      },
    });
  });

  test("a stored checkpoint is sought unchanged as the last delivered offset", () => {
    const { reads } = run(
      initialState(),
      start([{ topic: TOPIC, partition: 0, lastDelivered: 18 }]),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
    );
    expect(reads).toStrictEqual([
      {
        kind: "create_group",
        body: { client_agent: "expense-reports-browser" },
      },
      {
        kind: "join",
        groupId: GROUP_ID,
        body: {
          consumer_group: GROUP_ID,
          client_agent: "expense-reports-browser",
          interests: [{ topic: TOPIC, types: [COMPLETED_TYPE], ownership_filter: "entire_tenant" }],
        },
      },
      {
        kind: "seek",
        subscriptionId: SUBSCRIPTION_ID,
        body: {
          topology_version: 1,
          positions: {
            [TOPIC]: [{ partition: 0, value: 18 }],
          },
        },
      },
    ]);
  });

  test("a refused seek falls back to earliest once and marks the state replaying", () => {
    const seeking = run(
      initialState(),
      start([{ topic: TOPIC, partition: 0, lastDelivered: 18 }]),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
    );
    const refused = run(seeking.state, seekRefused);
    expect(refused.reads).toStrictEqual([
      {
        kind: "seek",
        subscriptionId: SUBSCRIPTION_ID,
        body: {
          topology_version: 1,
          positions: { [TOPIC]: [{ partition: 0, value: "earliest" }] },
        },
      },
    ]);
    expect(refused.state.replaying).toBe(true);

    // One earliest fallback per open: a second refusal backs off instead.
    const again = run(refused.state, seekRefused);
    expect(again.reads).toStrictEqual([{ kind: "wait", ms: 1000 }]);
    expect(again.state.replaying).toBe(false);
  });

  test("only event frames advance the checkpoint, to the last delivered sequence", () => {
    const { state } = run(
      initialState(),
      start(null),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
      seekAnswered,
      streamOpened,
      eventFrame(0, 19),
      heartbeatFrame,
      topologyFrame,
      controlFrame,
      // A replayed older frame does not move the checkpoint back.
      eventFrame(0, 18),
    );
    expect(checkpoint(state)).toStrictEqual([
      { topic: TOPIC, partition: 0, lastDelivered: 19 },
    ]);
  });

  test("event frames of several partitions keep one checkpoint row each", () => {
    const { state } = run(
      initialState(),
      start(null),
      groupCreated,
      joined([
        { topic: TOPIC, partition: 0 },
        { topic: TOPIC, partition: 2 },
      ]),
      seekAnswered,
      streamOpened,
      eventFrame(0, 19),
      eventFrame(2, 7),
    );
    expect(checkpoint(state)).toStrictEqual([
      { topic: TOPIC, partition: 0, lastDelivered: 19 },
      { topic: TOPIC, partition: 2, lastDelivered: 7 },
    ]);
  });

  test("a replay that reaches the last stored event refreshes the count once", () => {
    let state = initialState();
    for (const input of [
      start([{ topic: TOPIC, partition: 0, lastDelivered: 18 }]),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
      seekRefused,
      seekAnswered,
    ]) {
      state = reduce(state, input).state;
    }
    const opened = reduce(state, streamOpened);
    expect(opened.reads).toStrictEqual([]);

    // The replay starts at the retention floor, below the stored position.
    const behind = reduce(opened.state, eventFrame(0, 17));
    expect(behind.reads).toStrictEqual([]);

    const caughtUp = reduce(behind.state, eventFrame(0, 18));
    expect(caughtUp.reads).toStrictEqual([{ kind: "refresh_count" }]);

    const after = run(caughtUp.state, eventFrame(0, 19), eventFrame(0, 20));
    expect(after.reads).toStrictEqual([]);
  });

  test("the completed count advances past the shown cap and a replayed event id does not increment it", () => {
    const frames = [];
    for (let i = 1; i <= 22; i += 1) {
      frames.push(eventFrameWithId(eventId(i), 0, i));
    }
    const capped = run(
      initialState(),
      start(null),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
      seekAnswered,
      streamOpened,
      ...frames,
    );
    expect(capped.state.completedCount).toBe(22);
    expect(capped.state.completions.length).toBe(20);

    // An id the shown list still holds is deduped and counts once.
    const replayed = run(capped.state, eventFrameWithId(eventId(5), 0, 5));
    expect(replayed.state.completedCount).toBe(22);
    expect(replayed.state.completions.length).toBe(20);
  });

  test("a dropped stream joins again and seeks the stored offset unchanged", () => {
    const open = run(
      initialState(),
      start(null),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
      seekAnswered,
      streamOpened,
      eventFrame(0, 5),
    );
    const dropped = run(open.state, streamEnded);
    expect(dropped.reads).toStrictEqual([{ kind: "wait", ms: 1000 }]);

    const rejoined = run(dropped.state, backoffElapsed);
    expect(rejoined.reads).toStrictEqual([
      {
        kind: "join",
        groupId: GROUP_ID,
        body: {
          consumer_group: GROUP_ID,
          client_agent: "expense-reports-browser",
          interests: [{ topic: TOPIC, types: [COMPLETED_TYPE], ownership_filter: "entire_tenant" }],
        },
      },
    ]);

    const seeking = run(rejoined.state, joined([{ topic: TOPIC, partition: 0 }]));
    expect(seeking.reads).toStrictEqual([
      {
        kind: "seek",
        subscriptionId: SUBSCRIPTION_ID,
        body: {
          topology_version: 1,
          positions: { [TOPIC]: [{ partition: 0, value: 5 }] },
        },
      },
    ]);
  });

  test("a stale topology version re-reads the subscription and re-seeks once", () => {
    const seeking = run(
      initialState(),
      start([{ topic: TOPIC, partition: 0, lastDelivered: 18 }]),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
    );
    const stale = run(seeking.state, seekStale);
    expect(stale.reads).toStrictEqual([
      { kind: "read_subscription", subscriptionId: SUBSCRIPTION_ID },
    ]);

    const reseeking = run(stale.state, {
      type: "subscription_read",
      topologyVersion: 7,
      assigned: [{ topic: TOPIC, partition: 0 }],
    });
    expect(reseeking.reads).toStrictEqual([
      {
        kind: "seek",
        subscriptionId: SUBSCRIPTION_ID,
        body: {
          topology_version: 7,
          positions: { [TOPIC]: [{ partition: 0, value: 18 }] },
        },
      },
    ]);

    const staleAgain = run(reseeking.state, seekStale);
    expect(staleAgain.reads).toStrictEqual([{ kind: "wait", ms: 1000 }]);
  });

  test("unloading deletes the consumer group once, best effort", () => {
    const created = run(initialState(), start(null), groupCreated);
    const leaving = run(created.state, unload);
    expect(leaving.reads).toStrictEqual([{ kind: "delete_group", groupId: GROUP_ID }]);

    const leavingAgain = run(leaving.state, unload);
    expect(leavingAgain.reads).toStrictEqual([]);
  });

  test("a visit that never created its group has nothing to delete on unload", () => {
    const started = run(initialState(), start(null));
    const leaving = run(started.state, unload);
    expect(leaving.reads).toStrictEqual([]);
  });

  test("failed reconnects back off from 1s doubling to at most 30s", () => {
    let state = initialState();
    const waits = [];
    for (let round = 0; round < 6; round += 1) {
      const step = run(state, streamEnded);
      waits.push(step.reads[0].ms);
      state = run(step.state, backoffElapsed).state;
    }
    expect(waits).toStrictEqual([1000, 2000, 4000, 8000, 16000, 30000]);
  });

  test("a stream_ended after an open keeps the reducer reconnecting until it reopens", () => {
    const open = run(
      initialState(),
      start(null),
      groupCreated,
      joined([{ topic: TOPIC, partition: 0 }]),
      seekAnswered,
      streamOpened,
    );
    expect(open.state.everConnected).toBe(true);

    const dropped = run(open.state, streamEnded);
    expect(dropped.state.everConnected).toBe(true);
    expect(dropped.state.phase).toBe("waiting");
    expect(dropped.state.backoff.pending).toBe(true);

    const reopened = run(
      dropped.state,
      backoffElapsed,
      joined([{ topic: TOPIC, partition: 0 }]),
      seekAnswered,
      streamOpened,
    );
    expect(reopened.state.phase).toBe("open");
    expect(reopened.state.everConnected).toBe(true);

    // A feed that has never opened is not reconnecting.
    const fresh = run(initialState(), start(null), groupCreated);
    expect(fresh.state.everConnected).toBe(false);
  });

  test("inputs after an answered start that stalls at the group are retried through the backoff", () => {
    const started = run(initialState(), start(null));
    const failed = run(started.state, { type: "group_create_failed" });
    expect(failed.reads).toStrictEqual([{ kind: "wait", ms: 1000 }]);

    const retrying = run(failed.state, backoffElapsed);
    expect(retrying.reads).toStrictEqual([
      {
        kind: "create_group",
        body: { client_agent: "expense-reports-browser" },
      },
    ]);
  });
});
