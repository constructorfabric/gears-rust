// Every decision the page makes about its reads and its feed, as a pure
// reducer: `reduce(state, input)` gives the next state and the reads the
// page must start now. The page carries the reads out and feeds each answer
// back as an input.
//
// Reads: `{kind: "list"}`, `{kind: "count"}`, `{kind: "report", reportId}`,
// `{kind: "open_feed", since, lastEventId}` (`lastEventId` absent when the
// page has none) and `{kind: "wait", ms}` (answered by `backoff_elapsed`).
//
// Inputs: `start {stored}` (the cursor stored for this user, or null),
// `list_answered {list}`, `list_failed`, `count_answered {completedReports}`,
// `count_failed`, `report_answered {reportId, report}`,
// `report_failed {reportId}`, `frame {record}` (from `SseParser`),
// `feed_opened`, `feed_ended`, `open_failed`, `backoff_elapsed`.

// The most report reads in flight at once; later `report_ready` ids wait.
export const REPORT_READS_IN_FLIGHT = 4;
// The wait after a failed open or snapshot doubles from this, up to the max.
export const FIRST_BACKOFF_MS = 1_000;
export const MAX_BACKOFF_MS = 30_000;

export function initialState() {
  return {
    // The `id` of the last applied frame.
    lastId: null,
    // Reports whose read has not answered yet, each with the `id` of the
    // frame that queued its read, first frame wins: the oldest of them is
    // the reconnect cursor, so a failed read is replayed instead of lost.
    unconfirmed: {},
    // The `as_of` of the last snapshot's list: sent as `since`.
    asOf: null,
    // Reports shown, newest first, each once.
    cards: [],
    reports: { inFlight: [], waiting: [] },
    // The list and the count are each read one at a time; a request while
    // one is in flight is queued once. `issued` and `answered` count reads,
    // so a snapshot knows which answer was requested after it.
    listRead: serialRead(),
    countRead: serialRead(),
    // A snapshot is one list and one count read; one runs, one more waits.
    snapshot: { current: null, queued: false, started: 0 },
    // `awaiting_snapshot`: the feed opens when snapshot number `openAt`
    // answers (`Infinity` after a failed open, until its backoff ends).
    feed: { status: "idle", openAt: null },
    backoff: { pending: false, nextMs: FIRST_BACKOFF_MS },
    // True from the first open answer on, never cleared: the page's
    // connection indicator tells a feed that has been live once from one
    // still waiting for its first open.
    everConnected: false,
  };
}

// The cursor the page stores for its user: the oldest frame `id` whose
// report read has not answered yet, else the last applied frame `id`, and
// the snapshot `as_of`; null before the first snapshot.
export function cursor(state) {
  const unconfirmed = Object.values(state.unconfirmed);
  const id = unconfirmed.length === 0 ? state.lastId : unconfirmed[0];
  return state.asOf === null ? null : { id, as_of: state.asOf };
}

export function reduce(state, input) {
  const step = new Step(structuredClone(state));
  step.apply(input);
  return { state: step.state, reads: step.reads };
}

function serialRead() {
  return { inFlight: false, queued: false, issued: 0, answered: 0 };
}

// One reducer step: mutates its own copy of the state and collects reads.
class Step {
  constructor(state) {
    this.state = state;
    this.reads = [];
  }

  apply(input) {
    switch (input.type) {
      case "start":
        return this.#start(input.stored);
      case "list_answered":
        return this.#listAnswered(input.list);
      case "list_failed":
        return this.#listFailed();
      case "count_answered":
        return this.#countAnswered();
      case "count_failed":
        return this.#countFailed();
      case "report_answered":
        return this.#reportAnswered(input.reportId, input.report);
      case "report_failed":
        return this.#reportAnswered(input.reportId, null);
      case "frame":
        return this.#frame(input.record);
      case "feed_opened":
        return this.#feedOpened();
      case "feed_ended":
        return this.#feedEnded();
      case "open_failed":
        return this.#openFailed();
      case "backoff_elapsed":
        return this.#backoffElapsed();
      default:
        throw new Error(`unknown input ${input.type}`);
    }
  }

  // Only the stored `id` is used; the stored `as_of` belongs to another
  // snapshot, and this page reads its own.
  #start(stored) {
    this.state.lastId = stored === null ? null : stored.id;
    this.state.feed = { status: "awaiting_snapshot", openAt: this.#requestSnapshot() };
  }

  #listAnswered(list) {
    const forSnapshot = this.#serialAnswered(this.state.listRead, "list", "listMark", "listDone");
    this.#addCards(list.items);
    if (!forSnapshot) {
      return;
    }
    this.state.asOf = list.as_of;
    this.state.snapshot.current.listDone = true;
    this.#snapshotProgressed();
  }

  #listFailed() {
    if (this.#serialAnswered(this.state.listRead, "list", "listMark", "listDone")) {
      this.#snapshotFailed();
    }
  }

  #countAnswered() {
    const forSnapshot = this.#serialAnswered(this.state.countRead, "count", "countMark", "countDone");
    if (!forSnapshot) {
      return;
    }
    this.state.snapshot.current.countDone = true;
    this.#snapshotProgressed();
  }

  #countFailed() {
    if (this.#serialAnswered(this.state.countRead, "count", "countMark", "countDone")) {
      this.#snapshotFailed();
    }
  }

  #reportAnswered(reportId, report) {
    const reports = this.state.reports;
    reports.inFlight = reports.inFlight.filter((id) => id !== reportId);
    if (report !== null) {
      delete this.state.unconfirmed[reportId];
      this.#addCards([report]);
    }
    while (reports.inFlight.length < REPORT_READS_IN_FLIGHT && reports.waiting.length > 0) {
      const next = reports.waiting.shift();
      if (!this.#shows(next)) {
        this.#readReport(next);
      }
    }
  }

  #frame(record) {
    if (this.state.feed.status !== "open") {
      return;
    }
    let data;
    try {
      data = JSON.parse(record.data);
    } catch {
      return;
    }
    if (record.event === "report_ready") {
      this.#applyId(record.id);
      this.#reportReady(data.report_id, record.id);
    } else if (record.event === "report_completed") {
      this.#applyId(record.id);
      this.#requestSerial(this.state.countRead, "count");
    } else if (record.event === "cursor_reset") {
      this.#applyId(record.id);
      this.state.unconfirmed = {};
      this.#requestSnapshot();
    }
  }

  #feedOpened() {
    this.state.feed = { status: "open", openAt: null };
    this.state.backoff.nextMs = FIRST_BACKOFF_MS;
    this.state.everConnected = true;
  }

  // The lifetime ran out or the stream broke: reopen after the first
  // snapshot requested from now on.
  #feedEnded() {
    this.state.feed = { status: "awaiting_snapshot", openAt: this.#requestSnapshot() };
  }

  #openFailed() {
    this.state.feed = { status: "awaiting_snapshot", openAt: Infinity };
    this.#backOff();
  }

  #backoffElapsed() {
    this.state.backoff.pending = false;
    const target = this.#requestSnapshot();
    if (this.state.feed.status === "awaiting_snapshot") {
      this.state.feed.openAt = target;
    }
  }

  #applyId(id) {
    if (id !== null) {
      this.state.lastId = id;
    }
  }

  #reportReady(reportId, frameId) {
    const reports = this.state.reports;
    if (
      typeof reportId !== "string" ||
      this.#shows(reportId) ||
      reports.inFlight.includes(reportId) ||
      reports.waiting.includes(reportId)
    ) {
      return;
    }
    // First frame wins: a replayed ready frame must not move the rewind
    // point forward. A frame without an `id` cannot be replayed to, so it
    // stays out of the map and the cursor keeps the last applied id.
    if (frameId !== null && !(reportId in this.state.unconfirmed)) {
      this.state.unconfirmed[reportId] = frameId;
    }
    if (reports.inFlight.length < REPORT_READS_IN_FLIGHT) {
      this.#readReport(reportId);
    } else {
      reports.waiting.push(reportId);
    }
  }

  #readReport(reportId) {
    this.state.reports.inFlight.push(reportId);
    this.reads.push({ kind: "report", reportId });
  }

  #shows(reportId) {
    return this.state.cards.some((card) => card.report_id === reportId);
  }

  // Adds the reports not shown yet and keeps the cards newest first.
  #addCards(items) {
    const cards = this.state.cards;
    for (const item of items) {
      if (!this.#shows(item.report_id)) {
        cards.push(item);
      }
    }
    cards.sort(
      (a, b) =>
        Date.parse(b.completed_at) - Date.parse(a.completed_at) ||
        a.report_id.localeCompare(b.report_id),
    );
  }

  // Returns the number of the snapshot that will answer this request: the
  // one started now, or the queued one when a snapshot runs or a backoff
  // waits.
  #requestSnapshot() {
    const snapshot = this.state.snapshot;
    if (snapshot.current !== null || this.state.backoff.pending) {
      snapshot.queued = true;
      return snapshot.started + 1;
    }
    this.#startSnapshot();
    return snapshot.started;
  }

  #startSnapshot() {
    const snapshot = this.state.snapshot;
    snapshot.started += 1;
    snapshot.queued = false;
    snapshot.current = {
      number: snapshot.started,
      listMark: this.state.listRead.issued,
      countMark: this.state.countRead.issued,
      listDone: false,
      countDone: false,
    };
    this.#requestSerial(this.state.listRead, "list");
    this.#requestSerial(this.state.countRead, "count");
  }

  #snapshotProgressed() {
    const snapshot = this.state.snapshot;
    const current = snapshot.current;
    if (!current.listDone || !current.countDone) {
      return;
    }
    snapshot.current = null;
    const feed = this.state.feed;
    if (feed.status === "awaiting_snapshot" && current.number >= feed.openAt) {
      this.#openFeed();
    }
    if (snapshot.queued) {
      this.#startSnapshot();
    }
  }

  // A failed snapshot read counts as a failed open: back off, then read a
  // new snapshot (and open the feed after it, when one is pending).
  #snapshotFailed() {
    this.state.snapshot.current = null;
    this.#backOff();
  }

  #backOff() {
    const backoff = this.state.backoff;
    backoff.pending = true;
    this.reads.push({ kind: "wait", ms: backoff.nextMs });
    backoff.nextMs = Math.min(backoff.nextMs * 2, MAX_BACKOFF_MS);
  }

  #openFeed() {
    this.state.feed = { status: "opening", openAt: null };
    const unconfirmed = Object.values(this.state.unconfirmed);
    const lastEventId = unconfirmed.length === 0 ? this.state.lastId : unconfirmed[0];
    const read = { kind: "open_feed", since: this.state.asOf };
    if (lastEventId !== null) {
      read.lastEventId = lastEventId;
    }
    this.reads.push(read);
  }

  #requestSerial(slot, kind) {
    if (slot.inFlight) {
      slot.queued = true;
      return;
    }
    slot.inFlight = true;
    slot.issued += 1;
    this.reads.push({ kind });
  }

  // Frees the slot, starts its queued read, and says whether this answer is
  // the running snapshot's: the first answer to a read issued after the
  // snapshot started. Reads are answered in the order they were issued.
  #serialAnswered(slot, kind, markKey, doneKey) {
    slot.answered += 1;
    slot.inFlight = false;
    if (slot.queued) {
      slot.queued = false;
      this.#requestSerial(slot, kind);
    }
    const current = this.state.snapshot.current;
    return current !== null && !current[doneKey] && slot.answered > current[markKey];
  }
}
