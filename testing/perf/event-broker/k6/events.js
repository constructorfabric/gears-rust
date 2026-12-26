// Events as the gears of many tenants send them, see `lib/world.py`.
import crypto from 'k6/crypto';
import http from 'k6/http';
import { Counter } from 'k6/metrics';

export const world = JSON.parse(open('/results/world.json'));

const accepted = new Counter('eb_accepted_events');
const failures = new Counter('eb_failed_requests');

const hex = (bytes) => Array.from(new Uint8Array(bytes), (b) => b.toString(16).padStart(2, '0')).join('');
const id = (group, number) => `eb9e0000-0000-4000-${group}000-${number.toString(16).padStart(12, '0')}`;

/** A number from 0 to 1 that depends only on the arguments, so equal runs create equal events. */
function draw(number, salt) {
  let x = (number + Math.imul(salt, 0x9e3779b9)) | 0;
  x = Math.imul(x ^ (x >>> 16), 0x85ebca6b);
  x = Math.imul(x ^ (x >>> 13), 0xc2b2ae35);
  return ((x ^ (x >>> 16)) >>> 0) / 2 ** 32;
}

/** The first position in `limits` that is above `value`. */
function find(limits, value) {
  let low = 0;
  let high = limits.length - 1;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (limits[middle] > value) high = middle;
    else low = middle + 1;
  }
  return low;
}

function pickTenant(number) {
  let rest = draw(number, 1);
  const group = world.tenants.find((g) => (rest -= g.share) < 0) || world.tenants[world.tenants.length - 1];
  return { group, index: Math.floor(draw(number, 2) * group.count) };
}

/** `count` events of one tenant in one topic. `number` is the number of the first one in the whole run. */
export function eventsOfTenant(number, count, source, size) {
  const { group, index } = pickTenant(number);
  const home = draw(number, 3) < world.home_share;
  const types = world.topics[home ? group.homes[index % group.homes.length] : find(world.topic_limits, draw(number, 4))];
  const events = [];
  for (let n = number; n < number + count; n++) {
    const type = home ? Math.floor(index / group.homes.length) : Math.floor(draw(n, 5) * types.length);
    const kind = draw(n, 6);
    events.push(build(n, {
      type: types[type % types.length],
      tenant: id(8, group.first + index),
      // Filter A finds every 5th event, B every 16th, and C every 50th
      subject: kind < 0.2 ? world.order : kind < 0.22 ? world.refund : world.account,
      owner: draw(n, 7) < 1 / 16 ? id('a', group.first + index) : null,
    }, source, size));
  }
  return events;
}

/** The events of a reader before the first round: the same number for each filter. */
export function eventsOfReader(reader, source, size) {
  return Array.from({ length: world.seed }, (_, n) => build(n, {
    type: reader.type,
    tenant: reader.tenant,
    subject: n % 5 === 0 ? world.order : n % 5 === 1 ? world.refund : world.account,
    owner: n % 5 === 2 ? reader.user : null,
  }, source, size));
}

function build(number, { type, tenant, subject, owner }, source, size) {
  const event = {
    id: globalThis.crypto.randomUUID(),
    type,
    subject_tenant: tenant,
    source,
    subject: `object-${hex(crypto.randomBytes(6))}`,
    subject_type: subject,
    subject_owner: owner,
    occurred_at: new Date().toISOString(),
    data: { number, details: '' },
  };
  const rest = Math.max(0, size - JSON.stringify(event).length);
  event.data.details = hex(crypto.randomBytes(64)).repeat(Math.ceil(rest / 128)).slice(0, rest);
  return event;
}

export function publish(events) {
  const single = events.length === 1;
  const response = http.post(
    `${__ENV.URL}/cf/event-broker/v1/events${single ? '' : ':batch'}`,
    JSON.stringify(single ? events[0] : { events }),
    {
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${__ENV.TOKEN}` },
      tags: { name: 'publish' },
    },
  );
  if (response.status === 202) {
    accepted.add(events.length);
  } else {
    failures.add(1);
    console.error(`publish: ${response.status} ${response.error || response.body}`);
  }
}
