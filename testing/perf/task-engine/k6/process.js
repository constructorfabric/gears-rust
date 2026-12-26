// All workers together do the work for the tasks from number `FIRST` of the run, `TASKS` of them.
// For each task that a worker must claim, a worker of its tenant claims one task of this tenant. The claimed task
// says its own fate: the worker completes it, leaves it running, lets it wait, or reports an error.
import { sleep } from 'k6';
import { Counter, Trend } from 'k6/metrics';
import { call, creator, isClaimed, slice, token, world } from './tasks.js';
import { measured, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const WORKERS = Number(__ENV.WORKERS || 1);
const QUEUE = world.queues.main;

const counters = Object.fromEntries(
  ['done', 'running', 'waiting', 'failed'].map((name) => [name, new Counter(`te_${name}`)]),
);
const emptyClaims = new Counter('te_empty_claims');
const lost = new Counter('te_lost_tasks');
const times = Object.fromEntries(
  ['claim', 'start', 'progress', 'heartbeat', 'complete', 'fail', 'wait', 'task'].map(
    (name) => [name, new Trend(`te_${name}_duration`, true)],
  ),
);

export const options = {
  scenarios: {
    process: { executor: 'per-vu-iterations', vus: WORKERS, iterations: 1, maxDuration: __ENV.TIMEOUT || '60m' },
  },
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

// The worker session of this worker in each tenant. The engine opens one with the first task
const sessions = {};

/** One task of the tenant with its lease, or null. */
function claim(tenant) {
  // A task that another worker has just created or given back can be a moment late
  for (let attempt = 0; attempt < 3; attempt++) {
    const request = { queues: [QUEUE], worker_id: `agent-${worker()}`, max_tasks: 1, wait_secs: 0 };
    if (sessions[tenant]) request.session_id = sessions[tenant];
    const answer = call('POST', '/tasks/claim', token(tenant), 'claim', 200, request);
    if (!answer) return null;
    const claimed = answer.json();
    if (claimed.claims.length === 1) {
      times.claim.add(answer.timings.duration);
      sessions[tenant] = claimed.session_id;
      return claimed.claims[0];
    }
    emptyClaims.add(1);
    sleep(0.2);
  }
  return null;
}

/** Sends a request of the worker that holds the lease. Returns true if the engine accepted it. */
function act(name, path, tenant, lease, status, body) {
  const answer = call('POST', path, token(tenant), name, status, { lease_token: lease.lease_token, ...body });
  if (answer) times[name].add(answer.timings.duration);
  return Boolean(answer);
}

function work(tenant) {
  const started = Date.now();
  const claimed = claim(tenant);
  if (!claimed) {
    lost.add(1);
    console.error(`claim: no task for tenant ${tenant}`);
    return;
  }
  const { task, lease } = claimed;
  const path = `/tasks/${task.id}`;
  if (!act('start', `${path}/start`, tenant, lease, 200, {})) return;
  const fate = task.input.fate;
  let finished = false;
  if (fate === 'done') {
    finished = act('progress', `${path}/progress`, tenant, lease, 204, { progress: { percent: 50 } })
      && act('complete', `${path}/complete`, tenant, lease, 200, {
        result: { code: 'success', output: { number: task.input.number } },
      });
  } else if (fate === 'failed') {
    finished = act('fail', `${path}/fail`, tenant, lease, 200, {
      error: { domain: 'perf', code: 'BROKEN', message: 'failed by the test', retryable: false, fault: 'task' },
    });
  } else if (fate === 'waiting') {
    finished = act('wait', `${path}/wait-conditions`, tenant, lease, 200, {
      conditions: [{ kind: 'timer', resume_at: world.far }],
    });
  } else {
    // It stays running. One heartbeat, as a worker sends before it goes away
    const beat = call('POST', '/tasks/heartbeat', token(tenant), 'heartbeat', 200, {
      session_id: sessions[tenant], leases: [{ task_id: task.id, lease_token: lease.lease_token }],
    });
    if (beat) times.heartbeat.add(beat.timings.duration);
    finished = Boolean(beat) && beat.json('leases')[0].status === 'active';
  }
  if (!finished) return;
  counters[fate in counters ? fate : 'running'].add(1);
  times.task.add(Date.now() - started);
}

export default function () {
  const [begin, end] = slice(Number(__ENV.FIRST), Number(__ENV.TASKS), WORKERS, worker());
  measured(() => {
    for (let number = begin; number < end; number++) {
      if (isClaimed(number)) work(creator(number).tenant);
    }
  });
}
