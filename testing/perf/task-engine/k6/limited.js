// Fills the limited queue before the first round: LIMIT tasks run, and LIMIT more are queued. They stay so for the
// whole run, so every claim from this queue finds it at its limit.
import { Counter } from 'k6/metrics';
import { call, token, world } from './tasks.js';
import { measured } from './pt.js';

export { handleSummary } from './pt.js';

const LIMIT = Number(__ENV.LIMIT);
const running = new Counter('te_running');

export default function () {
  const bearer = token(Number(__ENV.TENANT));
  measured(() => {
    for (let number = 0; number < 2 * LIMIT; number++) {
      const name = `limited-${number}`;
      call('POST', '/tasks', bearer, 'create', 201, { type: world.limited_type, name, input: { number } }, {
        'Idempotency-Key': name,
      });
    }
    const answer = call('POST', '/tasks/claim', bearer, 'claim', 200, {
      queues: [world.queues.limited], worker_id: 'limited', max_tasks: 2 * LIMIT, wait_secs: 0,
    });
    if (!answer) return;
    for (const { task, lease } of answer.json('claims')) {
      if (call('POST', `/tasks/${task.id}/start`, bearer, 'start', 200, { lease_token: lease.lease_token })) running.add(1);
    }
  });
}
