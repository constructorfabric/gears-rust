import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  FetchDouble,
  KeycloakDouble,
  StorageDouble,
  settle,
} from "./doubles.test-support.js";
import { Page } from "./page.js";

const ALICE = { sub: "11000000-0000-4000-8000-000000000001", username: "alice" };
const BOB = { sub: "11000000-0000-4000-8000-000000000002", username: "bob" };
const ALICE_KEY = "expense-reports.feed.11000000-0000-4000-8000-000000000001";
const BOB_KEY = "expense-reports.feed.11000000-0000-4000-8000-000000000002";

const AS_OF_1 = "2026-12-03T10:00:00.000Z";
const AS_OF_2 = "2026-12-03T10:04:00.000Z";
const AS_OF_3 = "2026-12-03T10:08:00.000Z";

const LIST = "/reports/v1/reports?limit=20";
const COUNT = "/reports/v1/tenant-activity";
const SUBMIT = "/reports/v1/reports";
const FEED_1 = "/reports/v1/feed?since=2026-12-03T10%3A00%3A00.000Z";
const FEED_2 = "/reports/v1/feed?since=2026-12-03T10%3A04%3A00.000Z";
const FEED_3 = "/reports/v1/feed?since=2026-12-03T10%3A08%3A00.000Z";

const FIRST_ID = "21000000-0000-4000-8000-000000000001";
const SECOND_ID = "21000000-0000-4000-8000-000000000002";
const REPORT_1 = {
  report_id: FIRST_ID,
  travel_cents: 1500,
  meals_cents: 700,
  total_cents: 2200,
  completed_at: "2026-12-03T10:01:00Z",
};
const REPORT_2 = {
  report_id: SECOND_ID,
  travel_cents: 2000,
  meals_cents: 300,
  total_cents: 2300,
  completed_at: "2026-12-03T09:30:00Z",
};

const readyFrame = (id, reportId) =>
  `id: ${id}\nevent: report_ready\ndata: {"report_id":"${reportId}"}\n\n`;
const completedFrame = (id) =>
  `id: ${id}\nevent: report_completed\ndata: {"event_id":"31000000-0000-4000-8000-000000000001"}\n\n`;
const resetFrame = (id) =>
  `id: ${id}\nevent: cursor_reset\ndata: {"consumer":"my_reports"}\n\n`;

const restCall = (method, url, token) => ({
  call: "fetch",
  method,
  url,
  headers: { Authorization: `Bearer ${token}` },
});

// The api's answer to an open past its 32 feeds, as the process tests pin it.
const AT_CAPACITY = {
  type: "gts://gts.cf.core.errors.err.v1~cf.core.err.resource_exhausted.v1~",
  title: "Resource Exhausted",
  status: 429,
  detail: "the api serves at most 32 browser feeds at once; try again later",
  instance: "/reports/v1/feed",
  trace_id: "4bf92f3577b34da6a3ce929d0e0e4736",
  context: {
    resource_type: "gts.fabrikam.finance.reports.report.v1~",
    violations: [
      {
        subject: "browser_feeds",
        description: "at most 32 open browser feeds per api process",
      },
    ],
  },
};

function setUp({ user = ALICE, stored = {} } = {}) {
  const calls = [];
  const fetch = new FetchDouble(calls);
  vi.stubGlobal("fetch", fetch.fetch);
  const keycloak = new KeycloakDouble(calls, user);
  const storage = new StorageDouble(stored);
  const views = [];
  const page = new Page({
    keycloak,
    storage,
    onChange: (view) => views.push(view),
  });
  return { calls, fetch, keycloak, storage, views, page };
}

// Starts the page and answers its first snapshot (`items`, count 3).
async function loadSnapshot({ fetch, page }, items = []) {
  page.start();
  await settle();
  fetch.answer(LIST, 200, { as_of: AS_OF_1, items, next_before: null });
  fetch.answer(COUNT, 200, { completed_reports: 3 });
  await settle();
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("Page", () => {
  test("every rest call is preceded by updateToken(30) and carries the bearer", async () => {
    const page = setUp();
    await loadSnapshot(page);
    page.fetch.answerFeed(FEED_1);
    await settle();

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
    ]);
  });

  test("every feed open is preceded by updateToken(-1) and sends Last-Event-ID only when there is one", async () => {
    const fresh = setUp();
    await loadSnapshot(fresh);
    expect(fresh.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
    ]);

    const resumed = setUp({
      stored: {
        [ALICE_KEY]: '{"id":"5.17.18","as_of":"2026-12-01T08:00:00.000Z"}',
      },
    });
    await loadSnapshot(resumed);
    expect(resumed.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      {
        call: "fetch",
        method: "GET",
        url: FEED_1,
        headers: { "Last-Event-ID": "5.17.18", Authorization: "Bearer token-2" },
      },
    ]);
  });

  test("a 429 on open backs off, never calls login and retries with a fresh token", async () => {
    const page = setUp();
    await loadSnapshot(page);
    page.fetch.answer(FEED_1, 429, AT_CAPACITY);
    await settle();
    vi.advanceTimersByTime(999);
    await settle();

    const beforeRetry = [
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
    ];
    expect(page.calls).toStrictEqual(beforeRetry);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: ALICE_KEY },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":null,"as_of":"2026-12-03T10:00:00.000Z"}',
      },
    ]);

    vi.advanceTimersByTime(1);
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 3 });
    await settle();

    expect(page.calls).toStrictEqual([
      ...beforeRetry,
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-2"),
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_2, "token-3"),
    ]);
  });

  test("a feed open that gets no answer backs off and reopens with a fresh token", async () => {
    const page = setUp();
    await loadSnapshot(page);
    page.fetch.reject(FEED_1);
    await settle();
    vi.advanceTimersByTime(999);
    await settle();

    const beforeRetry = [
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
    ];
    expect(page.calls).toStrictEqual(beforeRetry);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: ALICE_KEY },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":null,"as_of":"2026-12-03T10:00:00.000Z"}',
      },
    ]);

    vi.advanceTimersByTime(1);
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 3 });
    await settle();

    expect(page.calls).toStrictEqual([
      ...beforeRetry,
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-2"),
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_2, "token-3"),
    ]);
  });

  test("a feed that ends makes the page refresh, read a new snapshot and reopen with the stored Last-Event-ID", async () => {
    const page = setUp();
    await loadSnapshot(page);
    const feed = page.fetch.answerFeed(FEED_1);
    await settle();
    feed.write(readyFrame("5.17.-", FIRST_ID));
    await settle();
    page.fetch.answer(`/reports/v1/reports/${FIRST_ID}`, 200, REPORT_1);
    feed.end();
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [REPORT_1], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 4 });
    await settle();

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", `/reports/v1/reports/${FIRST_ID}`, "token-2"),
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-2"),
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: -1 },
      {
        call: "fetch",
        method: "GET",
        url: FEED_2,
        headers: { "Last-Event-ID": "5.17.-", Authorization: "Bearer token-3" },
      },
    ]);
    expect(page.storage.items.get(ALICE_KEY)).toBe(
      '{"id":"5.17.-","as_of":"2026-12-03T10:04:00.000Z"}',
    );
  });

  test("no token is ever written to storage", async () => {
    const page = setUp();
    await loadSnapshot(page);
    const first = page.fetch.answerFeed(FEED_1);
    await settle();
    first.write(readyFrame("5.17.-", FIRST_ID));
    await settle();
    page.fetch.answer(`/reports/v1/reports/${FIRST_ID}`, 200, REPORT_1);
    first.write(completedFrame("5.17.18"));
    await settle();
    page.fetch.answer(COUNT, 200, { completed_reports: 4 });
    first.write(resetFrame("5.-.18"));
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [REPORT_1], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 4 });
    await settle();
    first.end();
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_3, items: [REPORT_1], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 4 });
    await settle();
    page.fetch.answerFeed(FEED_3);
    await settle();

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", `/reports/v1/reports/${FIRST_ID}`, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-2"),
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: -1 },
      {
        call: "fetch",
        method: "GET",
        url: FEED_3,
        headers: { "Last-Event-ID": "5.-.18", Authorization: "Bearer token-3" },
      },
    ]);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: ALICE_KEY },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":null,"as_of":"2026-12-03T10:00:00.000Z"}',
      },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":"5.17.-","as_of":"2026-12-03T10:00:00.000Z"}',
      },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":"5.17.18","as_of":"2026-12-03T10:00:00.000Z"}',
      },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":"5.-.18","as_of":"2026-12-03T10:00:00.000Z"}',
      },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":"5.-.18","as_of":"2026-12-03T10:04:00.000Z"}',
      },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":"5.-.18","as_of":"2026-12-03T10:08:00.000Z"}',
      },
    ]);
    expect(page.keycloak.issued).toStrictEqual(["token-1", "token-2", "token-3"]);
    expect(
      page.storage.log.filter((entry) =>
        page.keycloak.issued.some((token) =>
          JSON.stringify(entry).includes(token),
        ),
      ),
    ).toStrictEqual([]);
  });

  test("bob signed in after alice in the same browser starts without her cursor", async () => {
    const alicesCursor = '{"id":"5.17.18","as_of":"2026-12-01T08:00:00.000Z"}';
    const page = setUp({ user: BOB, stored: { [ALICE_KEY]: alicesCursor } });
    await loadSnapshot(page);

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
    ]);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: BOB_KEY },
      {
        call: "setItem",
        key: BOB_KEY,
        value: '{"id":null,"as_of":"2026-12-03T10:00:00.000Z"}',
      },
    ]);
    expect(Object.fromEntries(page.storage.items)).toStrictEqual({
      [ALICE_KEY]: alicesCursor,
      [BOB_KEY]: '{"id":null,"as_of":"2026-12-03T10:00:00.000Z"}',
    });
  });

  test("sign out closes the feed, clears the page and keeps the stored cursor", async () => {
    const page = setUp();
    await loadSnapshot(page, [REPORT_2]);
    const feed = page.fetch.answerFeed(FEED_1);
    await settle();
    feed.write(readyFrame("5.17.-", FIRST_ID));
    feed.write(completedFrame("5.17.18"));
    await settle();
    page.fetch.answer(`/reports/v1/reports/${FIRST_ID}`, 200, REPORT_1);
    await settle();
    expect(page.views.at(-1)).toStrictEqual({
      user: "alice",
      cards: [REPORT_1, REPORT_2],
      count: 3,
      notice: null,
    });

    page.page.signOut("http://127.0.0.1:8080/");
    await settle();
    page.fetch.answer(COUNT, 200, { completed_reports: 4 });
    await settle();
    vi.runAllTimers();
    await settle();

    expect(page.views.at(-1)).toStrictEqual({
      user: "alice",
      cards: [],
      count: null,
      notice: null,
    });
    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", `/reports/v1/reports/${FIRST_ID}`, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", COUNT, "token-2"),
      { call: "logout", options: { redirectUri: "http://127.0.0.1:8080/" } },
    ]);
    expect(page.fetch.abortedUrls()).toStrictEqual([FEED_1]);
    expect(page.fetch.pendingUrls()).toStrictEqual([]);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: ALICE_KEY },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":null,"as_of":"2026-12-03T10:00:00.000Z"}',
      },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":"5.17.-","as_of":"2026-12-03T10:00:00.000Z"}',
      },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":"5.17.18","as_of":"2026-12-03T10:00:00.000Z"}',
      },
    ]);
    expect(page.storage.items.get(ALICE_KEY)).toBe(
      '{"id":"5.17.18","as_of":"2026-12-03T10:00:00.000Z"}',
    );
  });

  test("submit posts the amounts with the bearer and adds no card until its report_ready", async () => {
    const page = setUp();
    await loadSnapshot(page);
    const feed = page.fetch.answerFeed(FEED_1);
    await settle();

    page.page.submit(1500, 700);
    await settle();
    page.fetch.answer(SUBMIT, 202, { report_id: FIRST_ID });
    await settle();
    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      {
        call: "fetch",
        method: "POST",
        url: SUBMIT,
        headers: { "Content-Type": "application/json", Authorization: "Bearer token-2" },
        body: { travel_cents: 1500, meals_cents: 700 },
      },
    ]);
    expect(page.views.at(-1)).toStrictEqual({
      user: "alice",
      cards: [],
      count: 3,
      notice: null,
    });

    feed.write(readyFrame("5.17.-", FIRST_ID));
    await settle();
    page.fetch.answer(`/reports/v1/reports/${FIRST_ID}`, 200, REPORT_1);
    await settle();
    expect(page.views.at(-1)).toStrictEqual({
      user: "alice",
      cards: [REPORT_1],
      count: 3,
      notice: null,
    });

    page.page.submit(0, 700);
    await settle();
    page.fetch.answer(SUBMIT, 400, { status: 400, title: "Bad Request" });
    await settle();
    expect(page.views.at(-1)).toStrictEqual({
      user: "alice",
      cards: [REPORT_1],
      count: 3,
      notice: "Not submitted (400)",
    });
  });

  test("a report read answered 404 adds no card and lets the waiting report read go", async () => {
    const THIRD_ID = "21000000-0000-4000-8000-000000000003";
    const FOURTH_ID = "21000000-0000-4000-8000-000000000004";
    const FIFTH_ID = "21000000-0000-4000-8000-000000000005";
    const page = setUp();
    await loadSnapshot(page);
    const feed = page.fetch.answerFeed(FEED_1);
    await settle();
    feed.write(
      readyFrame("5.17.-", FIRST_ID) +
        readyFrame("5.18.-", SECOND_ID) +
        readyFrame("5.19.-", THIRD_ID) +
        readyFrame("5.20.-", FOURTH_ID) +
        readyFrame("5.21.-", FIFTH_ID),
    );
    await settle();
    page.fetch.answer(`/reports/v1/reports/${FIRST_ID}`, 404, {
      status: 404,
      title: "Not Found",
    });
    await settle();

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", `/reports/v1/reports/${FIRST_ID}`, "token-2"),
      restCall("GET", `/reports/v1/reports/${SECOND_ID}`, "token-2"),
      restCall("GET", `/reports/v1/reports/${THIRD_ID}`, "token-2"),
      restCall("GET", `/reports/v1/reports/${FOURTH_ID}`, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", `/reports/v1/reports/${FIFTH_ID}`, "token-2"),
    ]);
    expect(page.views.at(-1)).toStrictEqual({
      user: "alice",
      cards: [],
      count: 3,
      notice: null,
    });
  });

  test("a broken feed stream reads a new snapshot and reopens with the last id", async () => {
    const page = setUp();
    await loadSnapshot(page, [REPORT_1]);
    const feed = page.fetch.answerFeed(FEED_1);
    await settle();
    feed.write(readyFrame("5.17.-", FIRST_ID));
    await settle();
    feed.fail();
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [REPORT_1], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 3 });
    await settle();

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-2"),
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: -1 },
      {
        call: "fetch",
        method: "GET",
        url: FEED_2,
        headers: { "Last-Event-ID": "5.17.-", Authorization: "Bearer token-3" },
      },
    ]);
    expect(page.fetch.pendingUrls()).toStrictEqual([FEED_2]);
  });

  test("a frame the page cannot apply closes its request and opens one feed again", async () => {
    const page = setUp();
    await loadSnapshot(page);
    const feed = page.fetch.answerFeed(FEED_1);
    await settle();
    feed.write("id: 5.17.-\nevent: report_ready\ndata: null\n\n");
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 3 });
    await settle();

    expect(page.fetch.abortedUrls()).toStrictEqual([FEED_1]);
    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-2"),
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_2, "token-3"),
    ]);
    expect(page.fetch.pendingUrls()).toStrictEqual([FEED_2]);
  });
});
