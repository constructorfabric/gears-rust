// Workers send one kind of read request again and again, for one tenant after another.
//   KIND=task     get a task
//   KIND=events   get the history of a task
//   KIND=search   get `PAGES` pages of a search, QUERY is its query string
//   KIND=count    count the tasks of a search
//   KIND=replay   create a task again with the idempotency key of an existing one
// TENANTS is a JSON list of tenant numbers. TOKEN, if set, is used for all requests instead of the tokens of the tenants.
import { Counter, Trend } from 'k6/metrics';
import { call, newTask, token, world } from './tasks.js';
import { repeat, TREND_STATS, worker } from './pt.js';

export { handleSummary } from './pt.js';

const WORKERS = Number(__ENV.WORKERS || 1);
const KIND = __ENV.KIND;
const QUERY = __ENV.QUERY || '';
const PAGES = Number(__ENV.PAGES || 1);
const LEAST = Number(__ENV.LEAST || 0);
// The numbers of the tenants that send the requests, and their tokens
const NUMBERS = JSON.parse(__ENV.TENANTS || '[]');
const TOKENS = __ENV.TOKEN ? [__ENV.TOKEN] : NUMBERS.map((tenant) => token(tenant));

const readTime = new Trend('te_read_duration', true);
const items = new Trend('te_items');
const wrong = new Counter('te_wrong_answers');

export const options = {
  scenarios: {
    read: { executor: 'per-vu-iterations', vus: WORKERS, iterations: 1, maxDuration: `${Number(__ENV.DURATION || 1) + 120}s` },
  },
  setupTimeout: '120s',
  summaryTrendStats: TREND_STATS,
  systemTags: ['status', 'method', 'name'],
};

/** The latest tasks of every tenant, for the tests that need the identifier of a task. */
export function setup() {
  if (KIND !== 'task' && KIND !== 'events') return { ids: [] };
  return {
    ids: TOKENS.map((bearer) => {
      const page = call('GET', '/tasks?limit=50&view=tiny', bearer, 'find tasks', 200);
      return page ? page.json('items').map((task) => task.id) : [];
    }),
  };
}

// The time of the requests of the read that runs now, in ms
let spent = 0;

/** A request of a read. Its time is added to the time of the read. */
function ask(method, path, bearer, name, body = null, headers = {}) {
  const answer = call(method, path, bearer, name, 200, body, headers);
  if (answer) spent += answer.timings.duration;
  return answer;
}

/** One read. Returns the number of items in the answer, or -1 if the answer is wrong. */
function read(turn, ids) {
  spent = 0;
  const who = turn % TOKENS.length;
  const bearer = TOKENS[who];
  if (KIND === 'task' || KIND === 'events') {
    const id = ids[who][Math.floor(turn / TOKENS.length) % ids[who].length];
    if (!id) return -1;
    const answer = ask('GET', `/tasks/${id}${KIND === 'events' ? '/events' : ''}`, bearer, KIND);
    if (!answer) return -1;
    return KIND === 'events' ? answer.json('items').length : Number(answer.json('id') === id);
  }
  if (KIND === 'count') {
    const answer = ask('GET', `/tasks/count${QUERY && '?'}${QUERY}`, bearer, 'count');
    return answer ? answer.json('count') : -1;
  }
  if (KIND === 'replay') {
    // The number of a first task of this tenant, see `creator()` of tasks.js
    const number = world.probes.indexOf(NUMBERS[who]) + world.probes.length * (turn % 3);
    const task = newTask(number, 'seed', Number(__ENV.INPUT_SIZE));
    const answer = ask('POST', '/tasks', bearer, 'replay', task, { 'Idempotency-Key': task.name });
    return answer ? Number(answer.json('name') === task.name) : -1;
  }
  let found = 0;
  let cursor = '';
  for (let page = 0; page < PAGES; page++) {
    const answer = ask('GET', `/tasks?${QUERY}${cursor && '&cursor='}${cursor}`, bearer, 'search');
    if (!answer) return -1;
    const body = answer.json();
    found += body.items.length;
    cursor = body.page_info.next_cursor;
    if (!cursor) break;
  }
  return found;
}

export default function ({ ids }) {
  let turn = worker();
  repeat((count) => {
    const found = read(turn, ids);
    turn += WORKERS;
    if (found < LEAST) {
      wrong.add(1);
      if (found >= 0) console.error(`${KIND}: ${found} items, expected at least ${LEAST}`);
    } else if (count) {
      readTime.add(spent);
      items.add(found);
    }
  }, { seconds: Number(__ENV.DURATION), loops: Number(__ENV.LOOPS), workers: WORKERS, warmup: 1 });
}
