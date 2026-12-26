// How late does a scheduled task start? A worker creates a task that must start in DELAY ms, waits for it with a
// long-poll claim, and completes it. The lateness is the time from the planned start until the answer of the claim.
// A worker can get the task of another worker of the same tenant. Each task says its own planned start.
import { Counter, Trend } from 'k6/metrics';
import { call, token, world } from './tasks.js';
import { repeat, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const WORKERS = Number(__ENV.WORKERS || 1);
const DELAY = Number(__ENV.DELAY || 1000);
const TENANTS = JSON.parse(__ENV.TENANTS);

const lateness = new Trend('te_lateness', true);
const early = new Counter('te_early_starts');
const lost = new Counter('te_lost_tasks');

export const options = {
  scenarios: {
    timer: { executor: 'per-vu-iterations', vus: WORKERS, iterations: 1, maxDuration: `${Number(__ENV.DURATION || 1) + 120}s` },
  },
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

let session;

export default function () {
  const tenant = TENANTS[worker() % TENANTS.length];
  const bearer = token(tenant);
  let turn = 0;
  repeat((count) => {
    const due = Date.now() + DELAY;
    const name = `${__ENV.SOURCE}-${worker()}-${turn++}`;
    const created = call('POST', '/tasks', bearer, 'create', 201, {
      type: world.timer_type, name, input: { number: turn, due }, run_after: new Date(due).toISOString(),
    }, { 'Idempotency-Key': name });
    if (!created) return;
    const request = { queues: [world.queues.timers], worker_id: `timer-${worker()}`, max_tasks: 1, wait_secs: 20 };
    if (session) request.session_id = session;
    const answer = call('POST', '/tasks/claim', bearer, 'claim', 200, request);
    const claimed = answer && answer.json();
    if (!claimed || claimed.claims.length !== 1) {
      lost.add(1);
      if (answer) console.error('claim: the scheduled task did not arrive in 20 seconds');
      return;
    }
    const late = Date.now() - claimed.claims[0].task.input.due;
    session = claimed.session_id;
    const { task, lease } = claimed.claims[0];
    const body = { lease_token: lease.lease_token };
    call('POST', `/tasks/${task.id}/start`, bearer, 'start', 200, body);
    call('POST', `/tasks/${task.id}/complete`, bearer, 'complete', 200, { ...body, result: { code: 'success' } });
    if (late < 0) {
      early.add(1);
      console.error(`claim: the task started ${-late} ms before its time`);
    } else if (count) {
      lateness.add(late);
    }
  }, { seconds: Number(__ENV.DURATION), loops: Number(__ENV.LOOPS), workers: WORKERS, warmup: 0 });
}
