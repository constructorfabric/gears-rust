// Each worker publishes its part of `EVENTS` events to Event Broker, for its own tenant.
import http from 'k6/http';
import { Counter } from 'k6/metrics';
import { enrichment, rawEvent } from './events.js';
import { measured, share, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const world = JSON.parse(__ENV.WORLD || '{}');
const WORKERS = Number(__ENV.WORKERS || 1);
const EVENTS = Number(__ENV.EVENTS);
const PER_REQUEST = Number(__ENV.EVENTS_PER_REQUEST);
const SIZE = Number(__ENV.EVENT_SIZE);
const FIRST_ROUND = __ENV.FIRST_ROUND === '1';
const ENRICHED = __ENV.ENRICHED === '1';

const accepted = new Counter('audit_accepted_events');
const failures = new Counter('audit_failed_requests');

export const options = {
  scenarios: {
    ingest: { executor: 'per-vu-iterations', vus: WORKERS, iterations: 1, maxDuration: __ENV.TIMEOUT },
  },
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

function publish(events, name) {
  const single = events.length === 1;
  const response = http.post(
    `${__ENV.URL}/cf/event-broker/v1/events${single ? '' : ':batch'}`,
    JSON.stringify(single ? events[0] : { events }),
    {
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${__ENV.TOKEN}` },
      tags: { name },
    },
  );
  const ok = response.status >= 200 && response.status < 300;
  if (!ok) {
    failures.add(1);
    console.error(`${name}: ${response.status} ${response.error || response.body}`);
  }
  return ok;
}

export default function () {
  const tenant = world.tenants[worker()];
  let left = share(EVENTS, WORKERS);
  let number = 0;
  measured(() => {
    while (left > 0) {
      const events = [];
      for (let i = 0; i < Math.min(left, PER_REQUEST); i++) {
        events.push(rawEvent(world, tenant, __ENV.SOURCE, SIZE, number++, FIRST_ROUND));
      }
      left -= events.length;
      let ok = publish(events, 'publish raw events');
      if (ok && ENRICHED) {
        ok = publish(events.map((event) => enrichment(world, event)), 'publish enrichments');
      }
      if (ok) accepted.add(events.length);
    }
  });
}
