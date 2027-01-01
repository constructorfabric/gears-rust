// Tasks as the users of many tenants create them, see `lib/world.py`.
import http from 'k6/http';
import { Counter } from 'k6/metrics';

export const world = JSON.parse(open('/results/world.json'));
export const API = `${__ENV.URL}/cf/task-engine/v1`;
// The first tasks of the tenants of the read tests, and not the tasks of a round
const SEED = __ENV.SEED === '1';

export const failures = new Counter('te_failed_requests');

const hex = (number, length) => number.toString(16).padStart(length, '0');

/** The token names the tenant and the user, as `token` of `lib/world.py`. User 0 of a tenant is also its worker. */
export function token(tenant, user = 0) {
  const { prefix, tenant_ids: tenants, user_ids: users } = world.tokens;
  return `${prefix}.${tenants}${hex(tenant, 12)}.${users}${hex(tenant, 8)}${hex(user, 4)}`;
}

/** A number from 0 to 1 that depends only on the arguments, so equal runs create equal tasks. */
export function draw(number, salt) {
  let x = (number + Math.imul(salt, 0x9e3779b9)) | 0;
  x = Math.imul(x ^ (x >>> 16), 0x85ebca6b);
  x = Math.imul(x ^ (x >>> 13), 0xc2b2ae35);
  return ((x ^ (x >>> 16)) >>> 0) / 2 ** 32;
}

/** The name of the first pair in `limits` whose limit is above `value`. */
const pick = (limits, value) => (limits.find(([, limit]) => value < limit) || limits[limits.length - 1])[0];

/** The tenant and the user that create the task with this number. */
export function creator(number) {
  if (SEED) return { tenant: world.probes[number % world.probes.length], user: 0 };
  // The first task of a new tenant, then the tasks of the busy tenants
  if (number % world.tasks_per_tenant === 0) return { tenant: 1 + number / world.tasks_per_tenant, user: 0 };
  let rest = draw(number, 1);
  const group = world.busy.find((g) => (rest -= g.share) < 0) || world.busy[world.busy.length - 1];
  const x = draw(number, 3);
  return { tenant: group.first + Math.floor(draw(number, 2) * group.count), user: Math.floor(x * x * group.users) };
}

/** What happens to the task with this number. */
export function fate(number) {
  if (SEED) return world.seed_fates[Math.floor(number / world.probes.length) % world.seed_fates.length];
  return pick(world.fates, draw(number, 4));
}

export const isClaimed = (number) => world.claimed_fates.includes(fate(number));

/** The numbers of this worker, if `count` numbers from `first` are divided between `workers`. */
export function slice(first, count, workers, worker) {
  const begin = first + Math.floor(count / workers) * worker + Math.min(worker, count % workers);
  return [begin, begin + Math.floor(count / workers) + (worker < count % workers ? 1 : 0)];
}

/** Text that depends only on the number of the task. */
function details(number, length) {
  let block = '';
  for (let part = 0; part < 8; part++) block += Math.floor(draw(number, 100 + part) * 2 ** 32).toString(16).padStart(8, '0');
  return block.repeat(Math.ceil(length / block.length)).slice(0, length);
}

/** The request that creates the task with this number. Equal numbers give equal requests. */
export function newTask(number, source, size) {
  const task = {
    type: pick(world.types, draw(number, 5)),
    name: `${source}-${number}`,
    input: { number, fate: fate(number), details: '' },
  };
  if (task.input.fate === 'scheduled') task.run_after = world.far;
  task.input.details = details(number, Math.max(0, size - JSON.stringify(task).length));
  return task;
}

/**
 * Sends a request for a user. Returns the response, or null if the status is not `expected`.
 * `name` is the name of the request in the metrics: a URL with an identifier would be a new name for every task.
 */
export function call(method, path, bearer, name, expected, body = null, headers = {}) {
  const response = http.request(method, API + path, body && JSON.stringify(body), {
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${bearer}`, ...headers }, tags: { name },
  });
  if (response.status !== expected) {
    failures.add(1);
    console.error(`${name}: ${response.status} ${response.error || response.body}`);
    return null;
  }
  return response;
}
