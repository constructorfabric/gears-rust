// Audit events as a gear sends them.
import crypto from 'k6/crypto';

const RECORD_NAMESPACE = '431d8cf0d9915b5681a703c76d27615e';

const hex = (bytes) => Array.from(new Uint8Array(bytes), (b) => b.toString(16).padStart(2, '0')).join('');

/** The current time with microseconds, which are always 0. */
const now = () => new Date().toISOString().replace('Z', '000Z');

/**
 * A raw event with about `size` bytes. `number` counts the events of one worker. It decides which events
 * the filters of the search tests find:
 *   A: every 5th event has a known actor
 *   B: every 4th event has the tag `security`, and every 16th also failed
 *   C: every 2nd event of the first round has a known label, so the matches are the oldest events
 */
export function rawEvent(world, tenant, source, size, number, firstRound) {
  const failed = number % 16 === 1;
  const object = hex(crypto.randomBytes(6));
  const event = {
    id: globalThis.crypto.randomUUID(),
    type: world.event_type,
    subject_tenant: tenant,
    source,
    subject: `object-${object}`,
    subject_type: world.subject_type,
    occurred_at: now(),
    data: {
      actor: {
        kind: 'user', id: number % 5 === 0 ? world.known_actor : globalThis.crypto.randomUUID(),
        tenant_id: tenant, self_managed_id: null,
        client_id: null, auth_method: null,
      },
      on_behalf_of: null,
      subject_tenant_path: [world.root, tenant],
      subject_self_managed_id: null,
      subject_label: `${firstRound && number % 2 === 0 ? world.known_label : 'Object'} ${object}`,
      subject_home_tenant_id: null,
      origin: { kind: 'internal', ip: null, user_agent: null, request_id: null },
      action: 'object.update',
      outcome: failed ? 'failure' : 'success',
      denied_by: null,
      reason_code: failed ? 'perf_failure' : null,
      correlation_id: null,
      tags: number % 4 === 1 ? ['security'] : [],
      payload: { new_value: 1, details: '' },
    },
  };
  const rest = Math.max(0, size - JSON.stringify(event).length);
  event.data.payload.details = hex(crypto.randomBytes(64)).repeat(Math.ceil(rest / 128)).slice(0, rest);
  return event;
}

/** The ID of the stored event: UUIDv5 of `<subject_tenant>|<occurred_at>|<id>`. */
function auditId(event) {
  const name = `${event.subject_tenant}|${event.occurred_at}|${event.id}`;
  const bytes = [];
  for (let i = 0; i < 32; i += 2) bytes.push(parseInt(RECORD_NAMESPACE.slice(i, i + 2), 16));
  for (let i = 0; i < name.length; i++) bytes.push(name.charCodeAt(i));
  const hash = new Uint8Array(crypto.sha1(new Uint8Array(bytes).buffer, 'binary')).slice(0, 16);
  hash[6] = (hash[6] & 0x0f) | 0x50;
  hash[8] = (hash[8] & 0x3f) | 0x80;
  return hex(hash).replace(/(.{8})(.{4})(.{4})(.{4})(.{12})/, '$1-$2-$3-$4-$5');
}

/** An enrichment of `event`. */
export function enrichment(world, event) {
  return {
    id: globalThis.crypto.randomUUID(),
    type: world.enrichment_type,
    subject_tenant: event.subject_tenant,
    source: event.source,
    subject: auditId(event),
    subject_type: world.record_type,
    occurred_at: now(),
    data: {
      event_occurred_at: event.occurred_at,
      status: 'done',
      reason_code: null,
      tags: ['risk-low'],
      attributes: { risk_score: '12', model: 'perf-1' },
    },
  };
}
