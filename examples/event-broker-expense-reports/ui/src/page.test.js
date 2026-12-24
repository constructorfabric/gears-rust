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
const ALICE_BROKER_KEY = "expense-reports.broker-feed.11000000-0000-4000-8000-000000000001";
const BOB_BROKER_KEY = "expense-reports.broker-feed.11000000-0000-4000-8000-000000000002";

const AS_OF_1 = "2026-12-03T10:00:00.000Z";
const AS_OF_2 = "2026-12-03T10:04:00.000Z";
const AS_OF_3 = "2026-12-03T10:08:00.000Z";

const LIST = "/reports/v1/reports?limit=20";
const COUNT = "/reports/v1/tenant-activity";
const SUBMIT = "/reports/v1/reports";
const FEED_1 = "/reports/v1/feed?since=2026-12-03T10%3A00%3A00.000Z";
const FEED_2 = "/reports/v1/feed?since=2026-12-03T10%3A04%3A00.000Z";
const FEED_3 = "/reports/v1/feed?since=2026-12-03T10%3A08%3A00.000Z";

const TOPIC = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
const COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~";
const GROUP_ID = "gts.cf.core.events.consumer_group.v1~41000000-0000-4000-8000-000000000001";
const SUBSCRIPTION_ID = "55000000-0000-4000-8000-000000000001";
const GROUPS = "/event-broker/v1/consumer-groups";
const GROUP_DELETE = `${GROUPS}/${GROUP_ID}`;
const SUBSCRIPTIONS = "/event-broker/v1/subscriptions";
const SEEK = `/event-broker/v1/subscriptions/${SUBSCRIPTION_ID}:seek`;
const BROKER_SSE = `/event-broker/v1/events:sse?subscription=${SUBSCRIPTION_ID}`;

const FIRST_ID = "21000000-0000-4000-8000-000000000001";
const SECOND_ID = "21000000-0000-4000-8000-000000000002";
const EVENT_1 = "31000000-0000-4000-8000-000000000001";
const EVENT_2 = "31000000-0000-4000-8000-000000000002";
const EVENT_3 = "31000000-0000-4000-8000-000000000003";
const eventId = (n) => `31000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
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

// A broker event frame: no SSE `id`, the position in the payload fields.
const brokerEventFrame = (eventId, partition, sequence, occurredAt) =>
  `event: event\ndata: ${JSON.stringify({
    kind: "event",
    payload: {
      id: eventId,
      type: COMPLETED,
      partition,
      sequence,
      occurred_at: occurredAt,
      data: {},
    },
  })}\n\n`;

const restCall = (method, url, token) => ({
  call: "fetch",
  method,
  url,
  headers: { Authorization: `Bearer ${token}` },
});

const jsonPostCall = (url, token, body) => ({
  call: "fetch",
  method: "POST",
  url,
  headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
  body,
});

const groupCreateCall = (token) => jsonPostCall(GROUPS, token, { client_agent: "expense-reports-browser" });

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

// The broker's answer to a SEEK it refuses (the api feed's recipe: read from
// earliest instead).
const SEEK_REFUSED = {
  type: "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
  title: "Invalid Argument",
  status: 400,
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

// Answers the broker chain of one open: the group, the JOIN, the SEEK and
// the stream. A refused SEEK (`seekStatus` 400) gets its earliest fallback.
async function openBrokerFeed({ fetch }, { seekStatus = 200, seekAnswer = {} } = {}) {
  fetch.answer(GROUPS, 201, { id: GROUP_ID });
  await settle();
  fetch.answer(SUBSCRIPTIONS, 201, {
    id: SUBSCRIPTION_ID,
    topology_version: 1,
    assigned: [{ topic: TOPIC, partition: 0 }],
  });
  await settle();
  fetch.answer(SEEK, seekStatus, seekAnswer);
  await settle();
  if (seekStatus !== 200) {
    fetch.answer(SEEK, 200, {});
    await settle();
  }
  return fetch.answerFeed(BROKER_SSE);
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      {
        call: "fetch",
        method: "GET",
        url: FEED_1,
        headers: { "Last-Event-ID": "5.17.18", Authorization: "Bearer token-2" },
      },
    ]);
  });

  test("the user view carries the token's tenant claim and no hardcoded tenant", async () => {
    const withClaim = setUp();
    withClaim.keycloak.tokenParsed.tenant_id = "a0000000-0000-4000-8000-000000000001";
    await loadSnapshot(withClaim);
    expect(withClaim.views.at(-1).user).toStrictEqual({
      name: "alice",
      tenantId: "a0000000-0000-4000-8000-000000000001",
    });

    const withoutClaim = setUp();
    await loadSnapshot(withoutClaim);
    expect(withoutClaim.views.at(-1).user).toStrictEqual({
      name: "alice",
      tenantId: null,
    });
  });

  test("the broker feed starts after sign-in: its group, join, seek and stream carry the whole bodies", async () => {
    const page = setUp();
    await loadSnapshot(page);
    await openBrokerFeed(page);

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      jsonPostCall(SUBSCRIPTIONS, "token-2", {
        consumer_group: GROUP_ID,
        client_agent: "expense-reports-browser",
        interests: [{ topic: TOPIC, types: [COMPLETED], ownership_filter: "entire_tenant" }],
      }),
      { call: "updateToken", minValidity: 30 },
      jsonPostCall(SEEK, "token-2", {
        topology_version: 1,
        positions: { [TOPIC]: [{ partition: 0, value: "latest" }] },
      }),
      { call: "updateToken", minValidity: -1 },
      {
        call: "fetch",
        method: "GET",
        url: BROKER_SSE,
        headers: { Accept: "text/event-stream", Authorization: "Bearer token-3" },
      },
    ]);
  });

  test("a delivered completion adds the completed event and stores the last delivered offset", async () => {
    const page = setUp();
    await loadSnapshot(page);
    const feed = await openBrokerFeed(page);
    feed.write(brokerEventFrame(EVENT_1, 0, 1, "2026-12-03T10:00:00Z"));
    await settle();

    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "connecting" },
      activity: { count: 4, connection: "live" },
      completions: {
        completions: [{ event_id: EVENT_1, occurred_at: "2026-12-03T10:00:00Z" }],
        connection: "live",
      },
    });
    expect(page.storage.items.get(ALICE_BROKER_KEY)).toBe(
      JSON.stringify([{ topic: TOPIC, partition: 0, lastDelivered: 1 }]),
    );
  });

  test("the activity count survives the completions cap", async () => {
    const page = setUp();
    page.page.start();
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_1, items: [], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 5 });
    await settle();
    const feed = await openBrokerFeed(page);
    const frames = [];
    for (let i = 1; i <= 21; i += 1) {
      frames.push(brokerEventFrame(eventId(i), 0, i, `2026-12-03T10:${String(i).padStart(2, "0")}:00Z`));
    }
    feed.write(frames.join(""));
    await settle();

    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "connecting" },
      activity: { count: 26, connection: "live" },
      completions: {
        completions: [
          { event_id: eventId(21), occurred_at: "2026-12-03T10:21:00Z" },
          { event_id: eventId(20), occurred_at: "2026-12-03T10:20:00Z" },
          { event_id: eventId(19), occurred_at: "2026-12-03T10:19:00Z" },
          { event_id: eventId(18), occurred_at: "2026-12-03T10:18:00Z" },
          { event_id: eventId(17), occurred_at: "2026-12-03T10:17:00Z" },
          { event_id: eventId(16), occurred_at: "2026-12-03T10:16:00Z" },
          { event_id: eventId(15), occurred_at: "2026-12-03T10:15:00Z" },
          { event_id: eventId(14), occurred_at: "2026-12-03T10:14:00Z" },
          { event_id: eventId(13), occurred_at: "2026-12-03T10:13:00Z" },
          { event_id: eventId(12), occurred_at: "2026-12-03T10:12:00Z" },
          { event_id: eventId(11), occurred_at: "2026-12-03T10:11:00Z" },
          { event_id: eventId(10), occurred_at: "2026-12-03T10:10:00Z" },
          { event_id: eventId(9), occurred_at: "2026-12-03T10:09:00Z" },
          { event_id: eventId(8), occurred_at: "2026-12-03T10:08:00Z" },
          { event_id: eventId(7), occurred_at: "2026-12-03T10:07:00Z" },
          { event_id: eventId(6), occurred_at: "2026-12-03T10:06:00Z" },
          { event_id: eventId(5), occurred_at: "2026-12-03T10:05:00Z" },
          { event_id: eventId(4), occurred_at: "2026-12-03T10:04:00Z" },
          { event_id: eventId(3), occurred_at: "2026-12-03T10:03:00Z" },
          { event_id: eventId(2), occurred_at: "2026-12-03T10:02:00Z" },
        ],
        connection: "live",
      },
    });
    expect(page.storage.items.get(ALICE_BROKER_KEY)).toBe(
      JSON.stringify([{ topic: TOPIC, partition: 0, lastDelivered: 21 }]),
    );
  });

  test("a reopen after a drop keeps the seeded activity count", async () => {
    const page = setUp();
    page.page.start();
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_1, items: [], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 5 });
    await settle();
    const feed = await openBrokerFeed(page);
    feed.write(brokerEventFrame(EVENT_1, 0, 1, "2026-12-03T10:00:00Z"));
    await settle();
    feed.end();
    await settle();
    vi.advanceTimersByTime(1000);
    await settle();
    page.fetch.answer(SUBSCRIPTIONS, 201, {
      id: SUBSCRIPTION_ID,
      topology_version: 1,
      assigned: [{ topic: TOPIC, partition: 0 }],
    });
    await settle();
    page.fetch.answer(SEEK, 200, {});
    await settle();
    page.fetch.answerFeed(BROKER_SSE);
    await settle();

    // The reopened stream resets the broker's own per-open counter; the
    // page's count must not follow it down.
    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "connecting" },
      activity: { count: 6, connection: "live" },
      completions: {
        completions: [{ event_id: EVENT_1, occurred_at: "2026-12-03T10:00:00Z" }],
        connection: "live",
      },
    });
  });

  test("a replaying broker feed falls back to earliest and refreshes the count once it catches up", async () => {
    const page = setUp({
      stored: {
        [ALICE_BROKER_KEY]: JSON.stringify([
          { topic: TOPIC, partition: 0, lastDelivered: 2 },
        ]),
      },
    });
    await loadSnapshot(page);
    const feed = await openBrokerFeed(page, { seekStatus: 400, seekAnswer: SEEK_REFUSED });
    feed.write(brokerEventFrame(EVENT_1, 0, 1, "2026-12-03T10:00:00Z"));
    await settle();
    feed.write(brokerEventFrame(EVENT_2, 0, 2, "2026-12-03T10:01:00Z"));
    await settle();
    page.fetch.answer(COUNT, 200, { completed_reports: 7 });
    await settle();
    feed.write(brokerEventFrame(EVENT_3, 0, 3, "2026-12-03T10:02:00Z"));
    await settle();

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      jsonPostCall(SUBSCRIPTIONS, "token-2", {
        consumer_group: GROUP_ID,
        client_agent: "expense-reports-browser",
        interests: [{ topic: TOPIC, types: [COMPLETED], ownership_filter: "entire_tenant" }],
      }),
      { call: "updateToken", minValidity: 30 },
      jsonPostCall(SEEK, "token-2", {
        topology_version: 1,
        positions: { [TOPIC]: [{ partition: 0, value: 2 }] },
      }),
      { call: "updateToken", minValidity: 30 },
      jsonPostCall(SEEK, "token-2", {
        topology_version: 1,
        positions: { [TOPIC]: [{ partition: 0, value: "earliest" }] },
      }),
      { call: "updateToken", minValidity: -1 },
      {
        call: "fetch",
        method: "GET",
        url: BROKER_SSE,
        headers: { Accept: "text/event-stream", Authorization: "Bearer token-3" },
      },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", COUNT, "token-3"),
    ]);
    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "connecting" },
      activity: { count: 8, connection: "live" },
      completions: {
        completions: [
          { event_id: EVENT_3, occurred_at: "2026-12-03T10:02:00Z" },
          { event_id: EVENT_2, occurred_at: "2026-12-03T10:01:00Z" },
          { event_id: EVENT_1, occurred_at: "2026-12-03T10:00:00Z" },
        ],
        connection: "live",
      },
    });
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: ALICE_KEY },
      { call: "getItem", key: ALICE_BROKER_KEY },
      {
        call: "setItem",
        key: ALICE_KEY,
        value: '{"id":null,"as_of":"2026-12-03T10:00:00.000Z"}',
      },
      {
        call: "setItem",
        key: ALICE_BROKER_KEY,
        value: JSON.stringify([{ topic: TOPIC, partition: 0, lastDelivered: 3 }]),
      },
    ]);
  });

  test("sign out stops the broker feed and deletes its group, and a failed delete is ignored", async () => {
    const page = setUp();
    await loadSnapshot(page);
    const feed = await openBrokerFeed(page);
    feed.write(brokerEventFrame(EVENT_1, 0, 1, "2026-12-03T10:00:00Z"));
    await settle();

    page.page.signOut("http://127.0.0.1:8080/");
    await settle();
    page.fetch.reject(GROUP_DELETE);
    await settle();

    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      jsonPostCall(SUBSCRIPTIONS, "token-2", {
        consumer_group: GROUP_ID,
        client_agent: "expense-reports-browser",
        interests: [{ topic: TOPIC, types: [COMPLETED], ownership_filter: "entire_tenant" }],
      }),
      { call: "updateToken", minValidity: 30 },
      jsonPostCall(SEEK, "token-2", {
        topology_version: 1,
        positions: { [TOPIC]: [{ partition: 0, value: "latest" }] },
      }),
      { call: "updateToken", minValidity: -1 },
      {
        call: "fetch",
        method: "GET",
        url: BROKER_SSE,
        headers: { Accept: "text/event-stream", Authorization: "Bearer token-3" },
      },
      { call: "updateToken", minValidity: 30 },
      { call: "logout", options: { redirectUri: "http://127.0.0.1:8080/" } },
      restCall("DELETE", GROUP_DELETE, "token-3"),
    ]);
    expect(page.fetch.abortedUrls()).toStrictEqual([FEED_1, BROKER_SSE]);
    expect(page.fetch.pendingUrls()).toStrictEqual([FEED_1]);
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
    ];
    expect(page.calls).toStrictEqual(beforeRetry);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: ALICE_KEY },
      { call: "getItem", key: ALICE_BROKER_KEY },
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
    ];
    expect(page.calls).toStrictEqual(beforeRetry);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: ALICE_KEY },
      { call: "getItem", key: ALICE_BROKER_KEY },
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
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
      { call: "getItem", key: ALICE_BROKER_KEY },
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
    ]);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: BOB_KEY },
      { call: "getItem", key: BOB_BROKER_KEY },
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
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [REPORT_1, REPORT_2], connection: "live" },
      activity: { count: 3, connection: "connecting" },
      completions: { completions: [], connection: "connecting" },
    });

    page.page.signOut("http://127.0.0.1:8080/");
    await settle();
    page.fetch.answer(COUNT, 200, { completed_reports: 4 });
    await settle();
    vi.runAllTimers();
    await settle();

    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: null },
      activity: { count: null, connection: null },
      completions: { completions: [], connection: null },
    });
    expect(page.calls).toStrictEqual([
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", `/reports/v1/reports/${FIRST_ID}`, "token-2"),
      { call: "updateToken", minValidity: 30 },
      restCall("GET", COUNT, "token-2"),
      { call: "logout", options: { redirectUri: "http://127.0.0.1:8080/" } },
    ]);
    expect(page.fetch.abortedUrls()).toStrictEqual([FEED_1]);
    expect(page.fetch.pendingUrls()).toStrictEqual([GROUPS]);
    expect(page.storage.log).toStrictEqual([
      { call: "getItem", key: ALICE_KEY },
      { call: "getItem", key: ALICE_BROKER_KEY },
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      jsonPostCall(SUBMIT, "token-2", { travel_cents: 1500, meals_cents: 700 }),
    ]);
    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "live" },
      activity: { count: 3, connection: "connecting" },
      completions: { completions: [], connection: "connecting" },
    });

    feed.write(readyFrame("5.17.-", FIRST_ID));
    await settle();
    page.fetch.answer(`/reports/v1/reports/${FIRST_ID}`, 200, REPORT_1);
    await settle();
    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [REPORT_1], connection: "live" },
      activity: { count: 3, connection: "connecting" },
      completions: { completions: [], connection: "connecting" },
    });

    page.page.submit(0, 700);
    await settle();
    page.fetch.answer(SUBMIT, 400, { status: 400, title: "Bad Request" });
    await settle();
    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: "Not submitted (400)" },
      myReports: { cards: [REPORT_1], connection: "live" },
      activity: { count: 3, connection: "connecting" },
      completions: { completions: [], connection: "connecting" },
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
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
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "live" },
      activity: { count: 3, connection: "connecting" },
      completions: { completions: [], connection: "connecting" },
    });
  });

  test("a completion delivered before the api's first count answer is not counted on top of the seed", async () => {
    const fresh = setUp();
    fresh.page.start();
    await settle();
    fresh.fetch.answer(LIST, 200, { as_of: AS_OF_1, items: [], next_before: null });
    await settle();
    const feed = await openBrokerFeed(fresh);
    feed.write(brokerEventFrame(EVENT_1, 0, 1, "2026-12-03T10:00:00Z"));
    await settle();
    fresh.fetch.answer(COUNT, 200, { completed_reports: 3 });
    await settle();

    // The seed's number already includes the delivered completion, so the
    // frame's view showed no count and the seed answers into a clean slot.
    expect(fresh.views.at(-2)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "connecting" },
      activity: { count: null, connection: "live" },
      completions: {
        completions: [{ event_id: EVENT_1, occurred_at: "2026-12-03T10:00:00Z" }],
        connection: "live",
      },
    });
    expect(fresh.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "connecting" },
      activity: { count: 3, connection: "live" },
      completions: {
        completions: [{ event_id: EVENT_1, occurred_at: "2026-12-03T10:00:00Z" }],
        connection: "live",
      },
    });
  });

  test("the two broker sections receive the same connection value and my reports its own", async () => {
    const page = setUp();
    page.page.start();
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_1, items: [], next_before: null });
    await settle();
    const brokerFeed = await openBrokerFeed(page);
    brokerFeed.write(brokerEventFrame(EVENT_1, 0, 1, "2026-12-03T10:00:00Z"));
    await settle();

    // The broker stream is live while the api snapshot is still
    // incomplete: the count keeps its Loading state (initialization is
    // not the transport) and both broker sections carry the one shared
    // live value while my reports is still connecting.
    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "connecting" },
      activity: { count: null, connection: "live" },
      completions: {
        completions: [{ event_id: EVENT_1, occurred_at: "2026-12-03T10:00:00Z" }],
        connection: "live",
      },
    });

    // The api feed opens, ends and its reopen is refused: my reports
    // reconnects on its own while the broker sections stay live.
    page.fetch.answer(COUNT, 200, { completed_reports: 3 });
    await settle();
    const apiFeed = page.fetch.answerFeed(FEED_1);
    await settle();
    apiFeed.end();
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 3 });
    await settle();
    page.fetch.reject(FEED_2);
    await settle();

    expect(page.views.at(-1)).toStrictEqual({
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: [], connection: "reconnecting" },
      activity: { count: 3, connection: "live" },
      completions: {
        completions: [{ event_id: EVENT_1, occurred_at: "2026-12-03T10:00:00Z" }],
        connection: "live",
      },
    });
  });

  test("an unavailable backoff cap is the only unavailable state", async () => {
    // The api feed: a failed reopen below the cap reconnects; only the
    // backoff at its cap (nextMs 30_000) is unavailable.
    const page = setUp();
    await loadSnapshot(page);
    const feed = page.fetch.answerFeed(FEED_1);
    await settle();
    feed.end();
    await settle();
    page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [], next_before: null });
    page.fetch.answer(COUNT, 200, { completed_reports: 3 });
    await settle();

    const apiConnections = [];
    for (let attempt = 1; attempt <= 5; attempt += 1) {
      page.fetch.reject(FEED_2);
      await settle();
      apiConnections.push(page.views.at(-1).myReports.connection);
      if (attempt < 5) {
        vi.advanceTimersByTime(30000);
        await settle();
        page.fetch.answer(LIST, 200, { as_of: AS_OF_2, items: [], next_before: null });
        page.fetch.answer(COUNT, 200, { completed_reports: 3 });
        await settle();
      }
    }
    expect(apiConnections).toStrictEqual([
      "reconnecting",
      "reconnecting",
      "reconnecting",
      "reconnecting",
      "unavailable",
    ]);

    // The broker stream runs the same ladder on its own backoff: the
    // first drop ends a live stream, the further rounds refuse the
    // reopen, so the backoff accumulates like the api feed's.
    const brokerPage = setUp();
    await loadSnapshot(brokerPage);
    const stream = await openBrokerFeed(brokerPage);
    const brokerConnections = [];
    for (let attempt = 1; attempt <= 5; attempt += 1) {
      if (attempt === 1) {
        stream.end();
      } else {
        brokerPage.fetch.reject(BROKER_SSE);
      }
      await settle();
      brokerConnections.push(brokerPage.views.at(-1).completions.connection);
      if (attempt < 5) {
        vi.advanceTimersByTime(30000);
        await settle();
        brokerPage.fetch.answer(SUBSCRIPTIONS, 201, {
          id: SUBSCRIPTION_ID,
          topology_version: 1,
          assigned: [{ topic: TOPIC, partition: 0 }],
        });
        await settle();
        brokerPage.fetch.answer(SEEK, 200, {});
        await settle();
      }
    }
    expect(brokerConnections).toStrictEqual([
      "reconnecting",
      "reconnecting",
      "reconnecting",
      "reconnecting",
      "unavailable",
    ]);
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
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
    expect(page.fetch.pendingUrls()).toStrictEqual([GROUPS, FEED_2]);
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
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-1"),
      restCall("GET", COUNT, "token-1"),
      groupCreateCall("token-1"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_1, "token-2"),
      { call: "updateToken", minValidity: 30 },
      { call: "updateToken", minValidity: 30 },
      restCall("GET", LIST, "token-2"),
      restCall("GET", COUNT, "token-2"),
      { call: "updateToken", minValidity: -1 },
      restCall("GET", FEED_2, "token-3"),
    ]);
    expect(page.fetch.pendingUrls()).toStrictEqual([GROUPS, FEED_2]);
  });
});
