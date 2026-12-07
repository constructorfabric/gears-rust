import { authorized } from "./auth.js";
import {
  checkpoint,
  initialState as initialBrokerState,
  reduce as reduceBroker,
} from "./broker-feed.js";
import { cursor, initialState, reduce, MAX_BACKOFF_MS } from "./feed.js";
import { SseParser } from "./sse.js";

const CURSOR_KEY_PREFIX = "expense-reports.feed.";
const BROKER_KEY_PREFIX = "expense-reports.broker-feed.";
const GROUPS = "/event-broker/v1/consumer-groups";
const SUBSCRIPTIONS = "/event-broker/v1/subscriptions";
const SSE = "/event-broker/v1/events:sse?subscription=";
const TENANT_ACTIVITY = "/reports/v1/tenant-activity";

// A broker answer outside the statuses the feed steps on; the status is what
// the seek step reads (400 refuses the position, 412 stales the version).
class BrokerStatus extends Error {
  constructor(status) {
    super(`the broker answered ${status}`);
    this.name = "BrokerStatus";
    this.status = status;
  }
}

// The api feed's connection indicator, derived only from the reducer's
// state: open is live; the backoff at its cap is unavailable; a feed that
// has been live once and is not open is reconnecting; the rest is still
// connecting. The first snapshot (the cards' Loading) is initialization,
// not the transport, and stays out of the indicator.
function apiConnection(state) {
  if (state.feed.status === "open") {
    return "live";
  }
  if (state.backoff.pending && state.backoff.nextMs >= MAX_BACKOFF_MS) {
    return "unavailable";
  }
  if (state.everConnected) {
    return "reconnecting";
  }
  return "connecting";
}

// The broker feed's connection indicator, the same ladder as the api
// feed's over the broker reducer's phase. A stopped feed (the page is
// going away) renders no indicator.
function brokerConnection(state) {
  if (state.phase === "open") {
    return "live";
  }
  if (state.phase === "stopped") {
    return null;
  }
  if (state.backoff.pending && state.backoff.nextMs >= MAX_BACKOFF_MS) {
    return "unavailable";
  }
  if (state.everConnected) {
    return "reconnecting";
  }
  return "connecting";
}

// Carries out what the feed reducer decides: runs its reads and feed opens
// against the api, feeds the answers back, keeps the user's cursor in
// storage and hands every new view to `onChange`.
//
// Alongside it, the page runs the broker feed reducer: the visit's own
// broker consumer, whose reads go to the broker's REST surface through the
// edge's `/event-broker/` prefix and whose checkpoint lives in storage under
// the user's key.
export class Page {
  #keycloak;
  #storage;
  #onChange;
  #cursorKey;
  #brokerKey;
  #state = initialState();
  #brokerState = initialBrokerState();
  #notice = null;
  // The tenant's completed reports: the api's count read seeds it (its number
  // already includes every completion so far) and each completion the broker
  // delivers advances it; null until the seed has answered.
  #activityCount = null;
  #storedCursor = null;
  #storedBrokerCheckpoints = null;
  #feedAbort = null;
  #brokerFeedAbort = null;
  #backoffTimer = null;
  #brokerTimer = null;
  #stopped = false;

  constructor({ keycloak, storage, onChange }) {
    this.#keycloak = keycloak;
    this.#storage = storage;
    this.#onChange = onChange;
    this.#cursorKey = CURSOR_KEY_PREFIX + keycloak.tokenParsed.sub;
    this.#brokerKey = BROKER_KEY_PREFIX + keycloak.tokenParsed.sub;
    // The browser tells the page it is going away through `pagehide`; the
    // tests, which run without a window, call `unload` directly.
    if (typeof window !== "undefined") {
      window.addEventListener("pagehide", () => this.unload());
    }
  }

  start() {
    this.#dispatch({ type: "start", stored: this.#readCursor() });
    const stored = this.#readBrokerCheckpoints();
    if (stored !== null) {
      this.#storedBrokerCheckpoints = JSON.stringify(stored);
    }
    this.#dispatchBroker({ type: "start", stored });
  }

  async submit(travelCents, mealsCents) {
    let notice;
    try {
      const answer = await authorized(this.#keycloak, "/reports/v1/reports", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ travel_cents: travelCents, meals_cents: mealsCents }),
      });
      notice = answer.status === 202 ? null : `Not submitted (${answer.status})`;
    } catch {
      notice = "Not submitted (no answer)";
    }
    if (this.#stopped) {
      return;
    }
    this.#notice = notice;
    this.#render();
  }

  // Closes both feeds, deletes the broker's group and signs out at Keycloak.
  // The stored cursor and checkpoints stay under their user's keys.
  signOut(redirectUri) {
    this.unload();
    this.#activityCount = null;
    this.#notice = null;
    this.#onChange({
      user: this.#user(),
      form: { notice: null },
      myReports: { cards: [], connection: null },
      activity: { count: null, connection: null },
      completions: { completions: this.#brokerState.completions, connection: null },
    });
    this.#keycloak.logout({ redirectUri }).catch(() => {});
  }

  // The document is going away (pagehide) or the user signed out: stop both
  // feeds and delete the broker's group, best effort - the delete is not
  // awaited and a failure is ignored, the group ages out with retention.
  unload() {
    this.#stopped = true;
    this.#dispatchBroker({ type: "unload" });
    this.#feedAbort?.abort();
    this.#brokerFeedAbort?.abort();
    clearTimeout(this.#backoffTimer);
    clearTimeout(this.#brokerTimer);
  }

  #readCursor() {
    const stored = this.#storage.getItem(this.#cursorKey);
    if (stored === null) {
      return null;
    }
    try {
      const parsed = JSON.parse(stored);
      return typeof parsed.id === "string" ? { id: parsed.id, as_of: parsed.as_of } : null;
    } catch {
      return null;
    }
  }

  #dispatch(input) {
    if (this.#stopped) {
      return;
    }
    if (input.type === "count_answered") {
      this.#activityCount = input.completedReports;
    }
    const { state, reads } = reduce(this.#state, input);
    this.#state = state;
    this.#writeCursor();
    this.#render();
    for (const read of reads) {
      this.#run(read);
    }
  }

  #writeCursor() {
    const current = cursor(this.#state);
    if (current === null) {
      return;
    }
    const value = JSON.stringify(current);
    if (value !== this.#storedCursor) {
      this.#storage.setItem(this.#cursorKey, value);
      this.#storedCursor = value;
    }
  }

  #readBrokerCheckpoints() {
    const stored = this.#storage.getItem(this.#brokerKey);
    if (stored === null) {
      return null;
    }
    try {
      const rows = JSON.parse(stored);
      const valid =
        Array.isArray(rows) &&
        rows.every(
          (row) =>
            typeof row.topic === "string" &&
            typeof row.partition === "number" &&
            typeof row.lastDelivered === "number",
        );
      return valid ? rows : null;
    } catch {
      return null;
    }
  }

  #dispatchBroker(input) {
    if (this.#stopped && input.type !== "unload") {
      return;
    }
    const completedBefore = this.#brokerState.completedCount;
    const { state, reads } = reduceBroker(this.#brokerState, input);
    this.#brokerState = state;
    // The broker state counts each completion this visit delivered, cap
    // included; its delta counts only the completions this reduce added.
    const delivered = state.completedCount - completedBefore;
    if (delivered > 0 && this.#activityCount !== null) {
      this.#activityCount += delivered;
    }
    this.#writeBrokerCheckpoints();
    this.#render();
    for (const read of reads) {
      this.#runBroker(read);
    }
  }

  #writeBrokerCheckpoints() {
    const rows = checkpoint(this.#brokerState);
    if (rows.length === 0) {
      return;
    }
    const value = JSON.stringify(rows);
    if (value !== this.#storedBrokerCheckpoints) {
      this.#storage.setItem(this.#brokerKey, value);
      this.#storedBrokerCheckpoints = value;
    }
  }

  // One view object per section, each fed only by its own stream's state: the
  // api feed fills `myReports`, the broker feed fills `activity` and
  // `completions`, the submit path fills `form`. The broker feed's
  // indicator is computed once here and put in both broker sections: they
  // are two views of the one subscription and must always agree.
  #render() {
    const broker = brokerConnection(this.#brokerState);
    this.#onChange({
      user: this.#user(),
      form: { notice: this.#notice },
      myReports: {
        cards: this.#state.asOf === null ? null : this.#state.cards,
        connection: apiConnection(this.#state),
      },
      activity: { count: this.#activityCount, connection: broker },
      completions: { completions: this.#brokerState.completions, connection: broker },
    });
  }

  #user() {
    return {
      name: this.#keycloak.tokenParsed.preferred_username,
      tenantId: this.#keycloak.tokenParsed.tenant_id ?? null,
    };
  }

  #run(read) {
    switch (read.kind) {
      case "list":
        this.#get("/reports/v1/reports?limit=20").then(
          (list) => this.#dispatch({ type: "list_answered", list }),
          () => this.#dispatch({ type: "list_failed" }),
        );
        return;
      case "count":
        this.#get("/reports/v1/tenant-activity").then(
          (body) => this.#dispatch({ type: "count_answered", completedReports: body.completed_reports }),
          () => this.#dispatch({ type: "count_failed" }),
        );
        return;
      case "report":
        this.#get(`/reports/v1/reports/${encodeURIComponent(read.reportId)}`).then(
          (report) => this.#dispatch({ type: "report_answered", reportId: read.reportId, report }),
          () => this.#dispatch({ type: "report_failed", reportId: read.reportId }),
        );
        return;
      case "open_feed":
        this.#openFeed(read);
        return;
      case "wait":
        this.#backoffTimer = setTimeout(() => this.#dispatch({ type: "backoff_elapsed" }), read.ms);
        return;
      default:
        throw new Error(`unknown read ${read.kind}`);
    }
  }

  async #get(url) {
    const answer = await authorized(this.#keycloak, url);
    if (answer.status !== 200) {
      throw new Error(`${url} answered ${answer.status}`);
    }
    return answer.json();
  }

  // Opens the feed and applies its frames until it ends. Any answer but 200,
  // or a request that never got one, is a failed open.
  async #openFeed({ since, lastEventId }) {
    const abort = new AbortController();
    this.#feedAbort = abort;
    const headers = lastEventId === undefined ? {} : { "Last-Event-ID": lastEventId };
    let answer;
    try {
      answer = await authorized(
        this.#keycloak,
        `/reports/v1/feed?since=${encodeURIComponent(since)}`,
        { headers, signal: abort.signal },
        { forFeed: true },
      );
    } catch {
      this.#dispatch({ type: "open_failed" });
      return;
    }
    if (answer.status !== 200) {
      this.#dispatch({ type: "open_failed" });
      return;
    }
    this.#dispatch({ type: "feed_opened" });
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
          this.#dispatch({ type: "frame", record });
        }
      }
    } catch {
      // A broken stream, or a frame the page cannot apply, ends the feed
      // like its lifetime does.
    }
    // Closes this request before the reopen, so one feed is open at a time.
    abort.abort();
    this.#dispatch({ type: "feed_ended" });
  }

  // Carries out what the broker feed reducer decides.
  #runBroker(read) {
    switch (read.kind) {
      case "create_group":
        this.#brokerPost(GROUPS, read.body).then(
          (body) => this.#dispatchBroker({ type: "group_created", groupId: body.id }),
          () => this.#dispatchBroker({ type: "group_create_failed" }),
        );
        return;
      case "join":
        this.#brokerPost(SUBSCRIPTIONS, read.body).then(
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
        this.#brokerPost(`${SUBSCRIPTIONS}/${encodeURIComponent(read.subscriptionId)}:seek`, read.body).then(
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
        this.#brokerGet(`${SUBSCRIPTIONS}/${encodeURIComponent(read.subscriptionId)}`).then(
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
        this.#openBrokerStream(read);
        return;
      case "refresh_count":
        this.#get(TENANT_ACTIVITY).then(
          (body) =>
            this.#dispatch({ type: "count_answered", completedReports: body.completed_reports }),
          () => {},
        );
        return;
      case "delete_group":
        // Best effort: not awaited, a failure is ignored.
        authorized(this.#keycloak, `${GROUPS}/${encodeURIComponent(read.groupId)}`, {
          method: "DELETE",
        }).catch(() => {});
        return;
      case "wait":
        this.#brokerTimer = setTimeout(
          () => this.#dispatchBroker({ type: "backoff_elapsed" }),
          read.ms,
        );
        return;
      default:
        throw new Error(`unknown read ${read.kind}`);
    }
  }

  async #brokerPost(url, body) {
    const answer = await authorized(this.#keycloak, url, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    if (answer.status !== 200 && answer.status !== 201) {
      throw new BrokerStatus(answer.status);
    }
    return answer.json();
  }

  async #brokerGet(url) {
    const answer = await authorized(this.#keycloak, url);
    if (answer.status !== 200) {
      throw new BrokerStatus(answer.status);
    }
    return answer.json();
  }

  // Opens the broker's SSE stream and applies its frames until it ends. Any
  // answer but 200, or a request that never got one, is a dropped stream.
  async #openBrokerStream({ subscriptionId }) {
    const abort = new AbortController();
    this.#brokerFeedAbort = abort;
    let answer;
    try {
      answer = await authorized(
        this.#keycloak,
        `${SSE}${encodeURIComponent(subscriptionId)}`,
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
          this.#dispatchBroker({ type: "frame", record });
        }
      }
    } catch {
      // A broken stream ends the feed like its lifetime does.
    }
    // Closes this request before the reconnect, so one stream is open at a
    // time.
    abort.abort();
    this.#dispatchBroker({ type: "stream_ended" });
  }
}
