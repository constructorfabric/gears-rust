// Creates the events of the readers before the first round.
import { eventsOfReader, publish, world } from './events.js';
import { measured } from './pt.js';

export { handleSummary } from './pt.js';

const PER_REQUEST = 50;

export default function () {
  measured(() => {
    for (const reader of world.readers) {
      const events = eventsOfReader(reader, 'perf-seed', Number(__ENV.EVENT_SIZE));
      for (let i = 0; i < events.length; i += PER_REQUEST) publish(events.slice(i, i + PER_REQUEST));
    }
  });
}
