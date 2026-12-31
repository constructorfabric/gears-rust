// All workers together create the tasks from number `FIRST` of the run, `TASKS` of them.
// The creator of a task with the fate `cancelled` cancels it at once, while it is queued.
import { Counter, Trend } from 'k6/metrics';
import { call, creator, newTask, slice, token } from './tasks.js';
import { measured, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const WORKERS = Number(__ENV.WORKERS || 1);

const created = new Counter('te_created');
const cancelled = new Counter('te_cancelled');
const scheduled = new Counter('te_scheduled');
const wrong = new Counter('te_wrong_answers');
const createTime = new Trend('te_create_duration', true);
const cancelTime = new Trend('te_cancel_duration', true);

export const options = {
  scenarios: {
    create: { executor: 'per-vu-iterations', vus: WORKERS, iterations: 1, maxDuration: __ENV.TIMEOUT || '60m' },
  },
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

export default function () {
  const [begin, end] = slice(Number(__ENV.FIRST), Number(__ENV.TASKS), WORKERS, worker());
  measured(() => {
    for (let number = begin; number < end; number++) {
      const { tenant, user } = creator(number);
      const task = newTask(number, __ENV.SOURCE, Number(__ENV.INPUT_SIZE));
      const answer = call('POST', '/tasks', token(tenant, user), 'create', 201, task, {
        'Idempotency-Key': task.name,
      });
      if (!answer) continue;
      createTime.add(answer.timings.duration);
      created.add(1);
      const state = answer.json('state');
      if (task.input.fate === 'scheduled') scheduled.add(1);
      if (state !== (task.input.fate === 'scheduled' ? 'scheduled' : 'queued')) {
        wrong.add(1);
        console.error(`create: the new task is ${state}`);
      }
      if (task.input.fate !== 'cancelled') continue;
      const gone = call('POST', `/tasks/${answer.json('id')}/cancel`, token(tenant, user), 'cancel', 200, {
        mode: 'requested', reason: 'performance test',
      });
      if (!gone) continue;
      cancelTime.add(gone.timings.duration);
      if (gone.json('state') === 'cancelled') cancelled.add(1);
      else wrong.add(1);
    }
  });
}
