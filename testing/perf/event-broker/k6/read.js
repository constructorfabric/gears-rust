// Workers read the latest events of one reader after another, as a consumer does:
// each read joins a consumer group, sets the position, and reads the stream until the page is full.
// The first page of each reader comes from the database, the next ones mostly from the cache of the broker.
import sse from 'k6/x/sse';
import http from 'k6/http';
import { Counter, Trend } from 'k6/metrics';
import { measured, repeat, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const API = `${__ENV.URL}/cf/event-broker/v1`;
const READERS = JSON.parse(__ENV.READERS || '[]');
const INTEREST = JSON.parse(__ENV.INTEREST || '{}');
const PAGE = Number(__ENV.PAGE);
const WORKERS = Number(__ENV.WORKERS || 1);
// The broker sends a heartbeat every 5 seconds, so the script notices a page that never gets full
const STREAM_TIMEOUT = 30000;

const trends = (name) => Object.fromEntries(
  ['read', 'join', 'seek', 'stream'].map((part) => [part, new Trend(`eb_${name}_${part}_duration`, true)]),
);
const first = trends('first');
const repeated = trends('repeated');
const failures = new Counter('eb_failed_requests');
const wrong = new Counter('eb_wrong_pages');
// Unix time in ms. The rate of the reads is for the time of the repeated reads only
const repeatStarted = new Trend('eb_repeat_started');
const repeatFinished = new Trend('eb_repeat_finished');

export const options = {
  scenarios: {
    read: {
      executor: 'per-vu-iterations', vus: WORKERS, iterations: 1, maxDuration: `${Number(__ENV.DURATION || 1) + 120}s`,
    },
  },
  setupTimeout: '300s',
  teardownTimeout: '300s',
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

/** The readers are divided between the workers. With more workers than readers, several workers read for one reader. */
const owns = (number, reader) => (
  WORKERS >= READERS.length ? reader === number % READERS.length : reader % WORKERS === number
);

function request(method, path, reader, name, status, body = null) {
  const response = http.request(method, API + path, body && JSON.stringify(body), {
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${reader.token}` }, tags: { name },
  });
  if (response.status !== status) {
    failures.add(1);
    console.error(`${name}: ${response.status} ${response.error || response.body}`);
    return null;
  }
  return response;
}

/** Sequences of the events in the stream, until the page is full. */
function readPage(reader, subscription) {
  const page = [];
  const started = Date.now();
  const params = { headers: { Authorization: `Bearer ${reader.token}` }, tags: { name: 'stream' } };
  const response = sse.open(`${API}/events:sse?subscription=${subscription}`, params, (client) => {
    client.on('event', (event) => {
      if (event.name === 'event' && page.length < PAGE) page.push(JSON.parse(event.data).payload.sequence);
      if (page.length === PAGE || event.name === 'control' || Date.now() - started > STREAM_TIMEOUT) client.close();
    });
  });
  if (response.status !== 200) {
    failures.add(1);
    console.error(`stream: ${response.status} ${response.error}`);
  }
  return page;
}

function read(reader, results) {
  const started = Date.now();
  const joined = request('POST', '/subscriptions', reader, 'join', 201, {
    consumer_group: reader.group,
    client_agent: 'perf-k6/1.0',
    interests: [{ topic: reader.topic, types: [reader.type], ...INTEREST }],
  });
  if (!joined) return;
  const subscription = joined.json();
  // All events of a tenant are in one partition of the topic
  const positions = subscription.assigned.map(({ partition }) => (
    { partition, value: partition === reader.partition ? reader.start : 'latest' }
  ));
  const sought = request('POST', `/subscriptions/${subscription.id}:seek`, reader, 'seek', 200, {
    topology_version: subscription.topology_version, positions: { [reader.topic]: positions },
  });
  if (sought) {
    const opened = Date.now();
    const page = readPage(reader, subscription.id);
    const finished = Date.now();
    if (page.length !== PAGE || page[PAGE - 1] !== reader.end) {
      wrong.add(1);
      console.error(`wrong page: ${page.length} events until ${page[page.length - 1]}, expected ${reader.end}`);
    } else {
      results.read.add(finished - started);
      results.join.add(joined.timings.duration);
      results.seek.add(sought.timings.duration);
      results.stream.add(finished - opened);
    }
  }
  request('DELETE', `/subscriptions/${subscription.id}`, reader, 'leave', 204);
}

/**
 * Creates the consumer groups: {worker: {reader: group}}. Every worker has its own groups, because the members of one
 * group would share the partitions of the topic. With FIRST=1, also does the first read of every reader, one after
 * another and before the load of the workers.
 */
export function setup() {
  const groups = {};
  for (let number = 0; number < WORKERS; number++) {
    groups[number] = {};
    READERS.forEach((reader, index) => {
      if (!owns(number, index)) return;
      const group = request('POST', '/consumer-groups', reader, 'create group', 201);
      if (group) groups[number][index] = group.json('id');
    });
  }
  if (__ENV.FIRST === '1') {
    // A reader can belong to any worker
    const owner = (index) => Object.keys(groups).find((number) => groups[number][index]);
    measured(() => READERS.forEach((reader, index) => {
      const number = owner(index);
      if (number !== undefined) read({ ...reader, group: groups[number][index] }, first);
    }));
  }
  return { groups };
}

export default function ({ groups }) {
  const mine = Object.entries(groups[worker()] || {}).map(([index, group]) => ({ ...READERS[index], group }));
  if (!mine.length) return;
  let next = 0;
  repeatStarted.add(Date.now());
  repeat(() => read(mine[next++ % mine.length], repeated), {
    seconds: Number(__ENV.DURATION), loops: Number(__ENV.LOOPS), workers: WORKERS,
  });
  repeatFinished.add(Date.now());
}

/** Otherwise the groups of all rounds would stay. Event Broker still keeps their positions, one row for each partition. */
export function teardown({ groups }) {
  Object.values(groups).forEach((mine) => Object.entries(mine).forEach(([index, group]) => {
    request('DELETE', `/consumer-groups/${encodeURIComponent(group)}`, READERS[index], 'delete group', 204);
  }));
}
