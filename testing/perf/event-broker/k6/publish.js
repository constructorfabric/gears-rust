// All workers together publish the events from number `FIRST` of the run, `EVENTS` of them.
import { eventsOfTenant, publish } from './events.js';
import { measured, share, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const WORKERS = Number(__ENV.WORKERS || 1);
const EVENTS = Number(__ENV.EVENTS);
const PER_REQUEST = Number(__ENV.EVENTS_PER_REQUEST);

export const options = {
  scenarios: {
    publish: { executor: 'per-vu-iterations', vus: WORKERS, iterations: 1, maxDuration: __ENV.TIMEOUT },
  },
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

export default function () {
  const before = Math.floor(EVENTS / WORKERS) * worker() + Math.min(worker(), EVENTS % WORKERS);
  let number = Number(__ENV.FIRST) + before;
  const end = number + share(EVENTS, WORKERS);
  measured(() => {
    while (number < end) {
      const count = Math.min(end - number, PER_REQUEST);
      publish(eventsOfTenant(number, count, __ENV.SOURCE, Number(__ENV.EVENT_SIZE)));
      number += count;
    }
  });
}
