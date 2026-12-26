// Each worker repeats one search in its own tenant.
import http from 'k6/http';
import { Counter, Trend } from 'k6/metrics';
import { repeat, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const TENANTS = JSON.parse(__ENV.TENANTS || '[""]');
const LIMIT = 50;
// The first requests of a worker open the connection. They are not measured.
const WARMUP = 3;

const duration = new Trend('audit_search_duration', true);
const found = new Trend('audit_found_events');
const failures = new Counter('audit_failed_requests');
const incomplete = new Counter('audit_incomplete_pages');

export const options = {
  scenarios: {
    search: {
      executor: 'per-vu-iterations',
      vus: TENANTS.length,
      iterations: 1,
      maxDuration: `${Number(__ENV.DURATION || 1) + 60}s`,
    },
  },
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

function search(url, params, measured) {
  const response = http.get(url, params);
  if (response.status !== 200) {
    failures.add(1);
    console.error(`search: ${response.status} ${response.error || response.body}`);
    return;
  }
  // The gear stops a slow search, and then returns a short page with a cursor and status 200
  const items = response.json('items.#');
  found.add(items);
  if (items < LIMIT && response.json('page_info.next_cursor')) incomplete.add(1);
  if (measured) duration.add(response.timings.duration);
}

export default function () {
  const tenant = TENANTS[worker()];
  const filter = [`subject_tenant eq ${tenant}`, __ENV.FILTER].filter(Boolean).join(' and ');
  const url = `${__ENV.URL}/cf/audit/v1/events?limit=${LIMIT}&$filter=${encodeURIComponent(filter)}`;
  const params = { headers: { Authorization: `Bearer ${__ENV.TOKEN}` }, tags: { name: 'search' } };
  repeat((measure) => search(url, params, measure), {
    seconds: Number(__ENV.DURATION), loops: Number(__ENV.LOOPS), workers: TENANTS.length, warmup: WARMUP,
  });
}
