import { describe, expect, test } from "vitest";
import { cursor, initialState, reduce } from "./feed.js";

const AS_OF_1 = "2026-12-03T10:00:00.000Z";
const AS_OF_2 = "2026-12-03T10:04:00.000Z";
const AS_OF_3 = "2026-12-03T10:08:00.000Z";

const reportId = (n) => `21000000-0000-4000-8000-00000000000${n}`;
const eventId = (n) => `31000000-0000-4000-8000-00000000000${n}`;

// Report n, completed n minutes after 09:00.
const report = (n) => ({
  report_id: reportId(n),
  travel_cents: 1000 * n,
  meals_cents: 100 * n,
  total_cents: 1100 * n,
  completed_at: `2026-12-03T09:0${n}:00Z`,
});

const ready = (id, n) => ({
  type: "frame",
  record: {
    id,
    event: "report_ready",
    data: JSON.stringify({ report_id: reportId(n) }),
  },
});
const completed = (id, n) => ({
  type: "frame",
  record: {
    id,
    event: "report_completed",
    data: JSON.stringify({ event_id: eventId(n) }),
  },
});
const reset = (id) => ({
  type: "frame",
  record: {
    id,
    event: "cursor_reset",
    data: JSON.stringify({ consumer: "my_reports" }),
  },
});
const listAnswered = (as_of, items) => ({
  type: "list_answered",
  list: { as_of, items, next_before: null },
});
const countAnswered = (completedReports) => ({
  type: "count_answered",
  completedReports,
});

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

// A page whose first snapshot (list `items`, count 3) answered and whose feed opened.
function opened(items, stored = null) {
  return run(
    initialState(),
    { type: "start", stored },
    listAnswered(AS_OF_1, items),
    countAnswered(3),
    { type: "feed_opened" },
  ).state;
}

describe("reduce", () => {
  test("a first load reads the list and the count, then opens the feed from the list's as_of", () => {
    const started = run(initialState(), { type: "start", stored: null });
    expect(started.reads).toStrictEqual([{ kind: "list" }, { kind: "count" }]);

    const listed = run(started.state, listAnswered(AS_OF_1, []));
    expect(listed.reads).toStrictEqual([]);

    const counted = run(listed.state, countAnswered(3));
    expect(counted.reads).toStrictEqual([
      { kind: "open_feed", since: AS_OF_1 },
    ]);
  });

  test("a stored cursor opens the feed with its id and this page's own as_of", () => {
    const { reads } = run(
      initialState(),
      {
        type: "start",
        stored: { id: "5.17.18", as_of: "2026-12-01T08:00:00.000Z" },
      },
      listAnswered(AS_OF_1, []),
      countAnswered(3),
    );

    expect(reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
      { kind: "open_feed", since: AS_OF_1, lastEventId: "5.17.18" },
    ]);
  });

  test("a report_ready already shown, in flight or waiting is not read again", () => {
    const state = opened([report(1)]);

    const shownInSnapshot = run(state, ready("5.1.-", 1));
    expect(shownInSnapshot.reads).toStrictEqual([]);

    const withoutId = run(state, {
      type: "frame",
      record: { id: "5.2.-", event: "report_ready", data: "{}" },
    });
    expect(withoutId.reads).toStrictEqual([]);

    const filled = run(
      shownInSnapshot.state,
      ready("5.2.-", 2),
      ready("5.3.-", 3),
      ready("5.4.-", 4),
      ready("5.5.-", 5),
      ready("5.6.-", 6),
    );
    expect(filled.reads).toStrictEqual([
      { kind: "report", reportId: reportId(2) },
      { kind: "report", reportId: reportId(3) },
      { kind: "report", reportId: reportId(4) },
      { kind: "report", reportId: reportId(5) },
    ]);

    const again = run(filled.state, ready("5.7.-", 2), ready("5.8.-", 6));
    expect(again.reads).toStrictEqual([]);
    expect(again.state.reports).toStrictEqual({
      inFlight: [reportId(2), reportId(3), reportId(4), reportId(5)],
      waiting: [reportId(6)],
    });

    const answered = run(again.state, {
      type: "report_answered",
      reportId: reportId(2),
      report: report(2),
    });
    expect(answered.reads).toStrictEqual([
      { kind: "report", reportId: reportId(6) },
    ]);

    const shownFromFrame = run(answered.state, ready("5.9.-", 2));
    expect(shownFromFrame.reads).toStrictEqual([]);

    // Report 7 waits; a reset's snapshot shows it before a slot frees.
    const shownWhileWaiting = run(
      shownFromFrame.state,
      ready("5.10.-", 7),
      reset("5.-.11"),
      listAnswered(AS_OF_2, [report(7)]),
      countAnswered(3),
      { type: "report_answered", reportId: reportId(3), report: report(3) },
    );
    expect(shownWhileWaiting.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
    ]);
    expect(shownWhileWaiting.state.reports).toStrictEqual({
      inFlight: [reportId(4), reportId(5), reportId(6)],
      waiting: [],
    });
  });

  test("at most four report reads are in flight and the fifth waits", () => {
    const burst = run(
      opened([]),
      ready("5.1.-", 1),
      ready("5.2.-", 2),
      ready("5.3.-", 3),
      ready("5.4.-", 4),
      ready("5.5.-", 5),
      ready("5.6.-", 6),
    );
    expect(burst.reads).toStrictEqual([
      { kind: "report", reportId: reportId(1) },
      { kind: "report", reportId: reportId(2) },
      { kind: "report", reportId: reportId(3) },
      { kind: "report", reportId: reportId(4) },
    ]);

    const oneAnswered = run(burst.state, {
      type: "report_answered",
      reportId: reportId(1),
      report: report(1),
    });
    expect(oneAnswered.reads).toStrictEqual([
      { kind: "report", reportId: reportId(5) },
    ]);

    const drained = run(
      oneAnswered.state,
      { type: "report_answered", reportId: reportId(2), report: report(2) },
      { type: "report_answered", reportId: reportId(3), report: report(3) },
    );
    expect(drained.reads).toStrictEqual([
      { kind: "report", reportId: reportId(6) },
    ]);
    expect(drained.state.reports).toStrictEqual({
      inFlight: [reportId(4), reportId(5), reportId(6)],
      waiting: [],
    });
  });

  test("ten report_completed frames in a burst cause at most two count reads", () => {
    const burst = run(
      opened([]),
      ...[1, 2, 3, 4, 5, 6, 7, 8, 9].map((n) => completed(`5.-.${n}`, n)),
      completed("5.-.10", 0),
    );
    expect(burst.reads).toStrictEqual([{ kind: "count" }]);

    const first = run(burst.state, countAnswered(4));
    expect(first.reads).toStrictEqual([{ kind: "count" }]);

    const second = run(first.state, countAnswered(13));
    expect(second.reads).toStrictEqual([]);
  });

  test("a cursor_reset reads a new snapshot once and keeps the cards it shows", () => {
    const resetFrame = run(opened([report(2), report(1)]), reset("5.-.18"));
    expect(resetFrame.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
    ]);

    const answered = run(
      resetFrame.state,
      listAnswered(AS_OF_2, [report(3), report(2)]),
      countAnswered(4),
    );
    expect(answered.reads).toStrictEqual([]);
    expect(answered.state).toStrictEqual({
      lastId: "5.-.18",
      unconfirmed: {},
      asOf: AS_OF_2,
      cards: [report(3), report(2), report(1)],
      reports: { inFlight: [], waiting: [] },
      listRead: { inFlight: false, queued: false, issued: 2, answered: 2 },
      countRead: { inFlight: false, queued: false, issued: 2, answered: 2 },
      snapshot: { current: null, queued: false, started: 2 },
      feed: { status: "open", openAt: null },
      backoff: { pending: false, nextMs: 1000 },
      everConnected: true,
    });
    expect(cursor(answered.state)).toStrictEqual({
      id: "5.-.18",
      as_of: AS_OF_2,
    });
  });

  test("two resets while a snapshot read is in flight cause one more snapshot read, not two", () => {
    const resets = run(
      opened([]),
      reset("5.-.18"),
      reset("5.-.-"),
      reset("5.-.-"),
    );
    expect(resets.reads).toStrictEqual([{ kind: "list" }, { kind: "count" }]);

    const first = run(
      resets.state,
      listAnswered(AS_OF_2, []),
      countAnswered(4),
    );
    expect(first.reads).toStrictEqual([{ kind: "list" }, { kind: "count" }]);
    expect(cursor(first.state)).toStrictEqual({ id: "5.-.-", as_of: AS_OF_2 });

    const second = run(first.state, listAnswered(AS_OF_3, []), countAnswered(4));
    expect(second.reads).toStrictEqual([]);
  });

  test("every applied frame moves the cursor id and keeps the snapshot's as_of", () => {
    const start = opened([]);
    expect(cursor(start)).toStrictEqual({ id: null, as_of: AS_OF_1 });

    const afterReady = run(start, ready("5.17.-", 1));
    expect(cursor(afterReady.state)).toStrictEqual({
      id: "5.17.-",
      as_of: AS_OF_1,
    });

    // Once the ready frame's read has answered, later frames move the
    // cursor again.
    const readAnswered = run(afterReady.state, {
      type: "report_answered",
      reportId: reportId(1),
      report: report(1),
    });
    expect(cursor(readAnswered.state)).toStrictEqual({
      id: "5.17.-",
      as_of: AS_OF_1,
    });

    const afterCompleted = run(readAnswered.state, completed("5.17.18", 1));
    expect(cursor(afterCompleted.state)).toStrictEqual({
      id: "5.17.18",
      as_of: AS_OF_1,
    });

    const withoutId = run(afterCompleted.state, {
      type: "frame",
      record: {
        id: null,
        event: "report_completed",
        data: JSON.stringify({ event_id: eventId(2) }),
      },
    });
    expect(cursor(withoutId.state)).toStrictEqual({
      id: "5.17.18",
      as_of: AS_OF_1,
    });
  });

  test("a feed_ended after an open leaves the reducer reconnecting until it reopens", () => {
    const open = opened([]);
    expect(open.everConnected).toBe(true);

    // The end alone arms no backoff: the feed waits for the snapshot it
    // requested, still known to have been live once.
    const ended = run(open, { type: "feed_ended" });
    expect(ended.state.everConnected).toBe(true);
    expect(ended.state.feed.status).toBe("awaiting_snapshot");
    expect(ended.state.backoff.pending).toBe(false);

    // A failed open after that end is the reconnecting path's second
    // input: the backoff is armed while the flag stays set.
    const failed = run(ended.state, { type: "open_failed" });
    expect(failed.state.everConnected).toBe(true);
    expect(failed.state.backoff.pending).toBe(true);

    const reopened = run(
      failed.state,
      { type: "backoff_elapsed" },
      listAnswered(AS_OF_2, []),
      countAnswered(3),
      { type: "feed_opened" },
    );
    expect(reopened.state.feed.status).toBe("open");
    expect(reopened.state.everConnected).toBe(true);

    // A feed that has never opened is not reconnecting.
    const fresh = run(initialState(), { type: "start", stored: null });
    expect(fresh.state.everConnected).toBe(false);
  });

  test("an ended feed reopens after a new snapshot with the last id and the new as_of", () => {
    const ended = run(opened([]), ready("5.17.-", 1), { type: "feed_ended" });
    expect(ended.reads).toStrictEqual([
      { kind: "report", reportId: reportId(1) },
      { kind: "list" },
      { kind: "count" },
    ]);
    const reopened = run(
      ended.state,
      listAnswered(AS_OF_2, []),
      countAnswered(3),
    );
    expect(reopened.reads).toStrictEqual([
      { kind: "open_feed", since: AS_OF_2, lastEventId: "5.17.-" },
    ]);

    // The end arrives while a reset's snapshot is in flight: the reopen
    // waits for the snapshot requested after the end.
    const resetThenEnd = run(opened([]), reset("5.-.18"), {
      type: "feed_ended",
    });
    expect(resetThenEnd.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
    ]);
    const resetSnapshot = run(
      resetThenEnd.state,
      countAnswered(3),
      listAnswered(AS_OF_2, []),
    );
    expect(resetSnapshot.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
    ]);
    const endSnapshot = run(
      resetSnapshot.state,
      listAnswered(AS_OF_3, []),
      countAnswered(3),
    );
    expect(endSnapshot.reads).toStrictEqual([
      { kind: "open_feed", since: AS_OF_3, lastEventId: "5.-.18" },
    ]);
  });

  test("failed opens wait one, two, four seconds up to thirty and a 200 resets the wait", () => {
    let state = run(
      initialState(),
      { type: "start", stored: null },
      listAnswered(AS_OF_1, []),
      countAnswered(3),
    ).state;
    const retries = [];
    for (let attempt = 0; attempt < 7; attempt += 1) {
      const step = run(
        state,
        { type: "open_failed" },
        { type: "backoff_elapsed" },
        listAnswered(AS_OF_2, []),
        countAnswered(3),
      );
      retries.push(step.reads);
      state = step.state;
    }
    const retry = (ms) => [
      { kind: "wait", ms },
      { kind: "list" },
      { kind: "count" },
      { kind: "open_feed", since: AS_OF_2 },
    ];
    expect(retries).toStrictEqual([
      retry(1000),
      retry(2000),
      retry(4000),
      retry(8000),
      retry(16000),
      retry(30000),
      retry(30000),
    ]);

    const afterOk = run(
      state,
      { type: "feed_opened" },
      { type: "feed_ended" },
      listAnswered(AS_OF_3, []),
      countAnswered(3),
      { type: "open_failed" },
    );
    expect(afterOk.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
      { kind: "open_feed", since: AS_OF_3 },
      { kind: "wait", ms: 1000 },
    ]);
  });

  test("a failed report read frees its slot and a failed snapshot read backs off like a failed open", () => {
    const burst = run(
      opened([]),
      ready("5.1.-", 1),
      ready("5.2.-", 2),
      ready("5.3.-", 3),
      ready("5.4.-", 4),
      ready("5.5.-", 5),
    );
    const failedReport = run(burst.state, {
      type: "report_failed",
      reportId: reportId(1),
    });
    expect(failedReport.reads).toStrictEqual([
      { kind: "report", reportId: reportId(5) },
    ]);
    expect(failedReport.state.cards).toStrictEqual([]);

    // A reset's snapshot fails while the feed stays open: back off, read
    // it again, and open nothing.
    const resetFailed = run(
      opened([]),
      reset("5.-.18"),
      { type: "list_failed" },
      countAnswered(4),
    );
    expect(resetFailed.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
      { kind: "wait", ms: 1000 },
    ]);
    const resetRetried = run(
      resetFailed.state,
      { type: "backoff_elapsed" },
      listAnswered(AS_OF_2, []),
      countAnswered(4),
    );
    expect(resetRetried.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
    ]);
    expect(cursor(resetRetried.state)).toStrictEqual({
      id: "5.-.18",
      as_of: AS_OF_2,
    });

    // An end's snapshot fails: back off, read it again, then reopen.
    const endFailed = run(
      opened([]),
      { type: "feed_ended" },
      { type: "count_failed" },
      listAnswered(AS_OF_2, []),
    );
    expect(endFailed.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
      { kind: "wait", ms: 1000 },
    ]);
    const endRetried = run(
      endFailed.state,
      { type: "backoff_elapsed" },
      listAnswered(AS_OF_3, []),
      countAnswered(4),
    );
    expect(endRetried.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
      { kind: "open_feed", since: AS_OF_3 },
    ]);
  });

  test("a failed report read keeps its frame as the reconnect cursor until a retry answers", () => {
    const failedRead = run(
      opened([]),
      ready("5.1.-", 1),
      { type: "report_failed", reportId: reportId(1) },
      completed("5.2.3", 2),
    );
    expect(failedRead.reads).toStrictEqual([
      { kind: "report", reportId: reportId(1) },
      { kind: "count" },
    ]);
    expect(failedRead.state.cards).toStrictEqual([]);
    expect(cursor(failedRead.state)).toStrictEqual({ id: "5.1.-", as_of: AS_OF_1 });

    // A replayed ready frame is read again but does not move the rewind
    // point: the report's first frame stays the cursor.
    const replayed = run(failedRead.state, ready("5.3.-", 1));
    expect(replayed.reads).toStrictEqual([{ kind: "report", reportId: reportId(1) }]);
    expect(cursor(replayed.state)).toStrictEqual({ id: "5.1.-", as_of: AS_OF_1 });

    const answered = run(replayed.state, {
      type: "report_answered",
      reportId: reportId(1),
      report: report(1),
    });
    expect(answered.reads).toStrictEqual([]);
    expect(cursor(answered.state)).toStrictEqual({ id: "5.3.-", as_of: AS_OF_1 });
  });

  test("a replayed ready frame after a failed read is read again", () => {
    const failedRead = run(
      opened([]),
      ready("5.1.-", 1),
      { type: "report_failed", reportId: reportId(1) },
    );
    expect(failedRead.reads).toStrictEqual([{ kind: "report", reportId: reportId(1) }]);
    expect(failedRead.state.cards).toStrictEqual([]);

    const replayed = run(failedRead.state, ready("5.2.-", 1));
    expect(replayed.reads).toStrictEqual([{ kind: "report", reportId: reportId(1) }]);
  });

  test("a cursor reset clears unconfirmed reads", () => {
    const failedRead = run(
      opened([]),
      ready("5.1.-", 1),
      { type: "report_failed", reportId: reportId(1) },
    );
    expect(cursor(failedRead.state)).toStrictEqual({ id: "5.1.-", as_of: AS_OF_1 });

    // The reset's snapshot list is the reconciliation, not the replay: the
    // cursor follows the reset frame again.
    const resetFrame = run(failedRead.state, reset("5.3.-"));
    expect(resetFrame.reads).toStrictEqual([{ kind: "list" }, { kind: "count" }]);
    expect(cursor(resetFrame.state)).toStrictEqual({ id: "5.3.-", as_of: AS_OF_1 });
  });

  test("a snapshot's count is the first count read after it, and a later failed count does not fail it", () => {
    // A count read in flight before the end does not answer for the
    // snapshot the end requests.
    const ended = run(opened([]), completed("5.17.18", 1), { type: "feed_ended" });
    expect(ended.reads).toStrictEqual([{ kind: "count" }, { kind: "list" }]);
    const olderCount = run(ended.state, countAnswered(4), listAnswered(AS_OF_2, []));
    expect(olderCount.reads).toStrictEqual([{ kind: "count" }]);
    const ownCount = run(olderCount.state, countAnswered(4));
    expect(ownCount.reads).toStrictEqual([
      { kind: "open_feed", since: AS_OF_2, lastEventId: "5.17.18" },
    ]);

    // The snapshot's own count answered; a count read a frame asked for
    // fails before the list answers.
    const resetFrame = run(opened([]), reset("5.-.18"), completed("5.-.19", 1));
    expect(resetFrame.reads).toStrictEqual([{ kind: "list" }, { kind: "count" }]);
    const counts = run(resetFrame.state, countAnswered(4), { type: "count_failed" });
    expect(counts.reads).toStrictEqual([{ kind: "count" }]);
    const listed = run(counts.state, listAnswered(AS_OF_2, []));
    expect(listed.reads).toStrictEqual([]);
    expect(cursor(listed.state)).toStrictEqual({ id: "5.-.19", as_of: AS_OF_2 });
    expect(listed.state.backoff).toStrictEqual({ pending: false, nextMs: 1000 });
  });

  test("an end during a backoff reads its snapshot only after the backoff", () => {
    const failed = run(opened([]), reset("5.-.18"), { type: "list_failed" }, countAnswered(4));
    expect(failed.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
      { kind: "wait", ms: 1000 },
    ]);

    const ended = run(failed.state, { type: "feed_ended" });
    expect(ended.reads).toStrictEqual([]);

    const elapsed = run(
      ended.state,
      { type: "backoff_elapsed" },
      listAnswered(AS_OF_2, []),
      countAnswered(4),
    );
    expect(elapsed.reads).toStrictEqual([
      { kind: "list" },
      { kind: "count" },
      { kind: "open_feed", since: AS_OF_2, lastEventId: "5.-.18" },
    ]);
  });
});
