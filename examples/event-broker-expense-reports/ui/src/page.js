import { authorized } from "./auth.js";
import { cursor, initialState, reduce } from "./feed.js";
import { SseParser } from "./sse.js";

const CURSOR_KEY_PREFIX = "expense-reports.feed.";

// Carries out what the feed reducer decides: runs its reads and feed opens
// against the api, feeds the answers back, keeps the user's cursor in
// storage and hands every new view to `onChange`.
export class Page {
  #keycloak;
  #storage;
  #onChange;
  #cursorKey;
  #state = initialState();
  #notice = null;
  #storedCursor = null;
  #feedAbort = null;
  #backoffTimer = null;
  #stopped = false;

  constructor({ keycloak, storage, onChange }) {
    this.#keycloak = keycloak;
    this.#storage = storage;
    this.#onChange = onChange;
    this.#cursorKey = CURSOR_KEY_PREFIX + keycloak.tokenParsed.sub;
  }

  start() {
    this.#dispatch({ type: "start", stored: this.#readCursor() });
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

  // Closes the feed, clears the page and signs out at Keycloak. The stored
  // cursor stays under its user's key.
  signOut(redirectUri) {
    this.#stopped = true;
    this.#feedAbort?.abort();
    clearTimeout(this.#backoffTimer);
    this.#onChange({ user: this.#user(), cards: [], count: null, notice: null });
    this.#keycloak.logout({ redirectUri }).catch(() => {});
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

  #render() {
    this.#onChange({
      user: this.#user(),
      cards: this.#state.asOf === null ? null : this.#state.cards,
      count: this.#state.count,
      notice: this.#notice,
    });
  }

  #user() {
    return this.#keycloak.tokenParsed.preferred_username;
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
}
