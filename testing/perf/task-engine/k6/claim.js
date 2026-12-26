// Workers ask for work that they cannot get, again and again, and do not wait for it.
//   KIND=idle      the queue has no task that the worker may claim: the answer has no task
//   KIND=blocked   the queue is at its limit: the answer is 429
// The tenants are TENANT_COUNT tenants from the number TENANT_FIRST. Each worker asks for one tenant after another.
import { Counter, Trend } from 'k6/metrics';
import { call, token, world } from './tasks.js';
import { repeat, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const WORKERS = Number(__ENV.WORKERS || 1);
const BLOCKED = __ENV.KIND === 'blocked';
const FIRST = Number(__ENV.TENANT_FIRST);
const COUNT = Number(__ENV.TENANT_COUNT);

const claimTime = new Trend('te_claim_duration', true);
const wrong = new Counter('te_wrong_answers');
const advised = new Counter('te_retry_after');

export const options = {
  scenarios: {
    claim: { executor: 'per-vu-iterations', vus: WORKERS, iterations: 1, maxDuration: `${Number(__ENV.DURATION || 1) + 120}s` },
  },
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

export default function () {
  let turn = worker();
  repeat((count) => {
    const tenant = FIRST + (turn % COUNT);
    turn += WORKERS;
    const answer = call('POST', '/tasks/claim', token(tenant), 'claim', BLOCKED ? 429 : 200, {
      queues: [world.queues[BLOCKED ? 'limited' : 'main']], worker_id: `idle-${worker()}`, max_tasks: 1, wait_secs: 0,
    });
    if (!answer) return;
    if (answer.headers['Retry-After']) advised.add(1);
    if (!BLOCKED && answer.json('claims').length) {
      // The test must not take a task: nobody would finish it
      wrong.add(1);
      console.error(`claim: tenant ${tenant} had a task to claim`);
    } else if (count) {
      claimTime.add(answer.timings.duration);
    }
  }, { seconds: Number(__ENV.DURATION), loops: Number(__ENV.LOOPS), workers: WORKERS, warmup: 1 });
}
