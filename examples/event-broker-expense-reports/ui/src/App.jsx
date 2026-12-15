import { useState } from "react";

// The demo realm's fixed tenant ids (deploy/compose/keycloak/realm.json): the
// row shows the token's own claim, the table only names the two demo tenants.
const TENANT_LABELS = {
  "a0000000-0000-4000-8000-000000000001": "Tenant A",
  "b0000000-0000-4000-8000-000000000002": "Tenant B",
};

// The tenant row's display: the demo label for a known tenant, the claim's
// UUID alone otherwise - never a guessed label. The lookup is own-property
// only, so a claim value like "constructor" renders as the bare value
// instead of an inherited property of the table.
const tenantDisplay = (tenantId) => {
  const label = Object.hasOwn(TENANT_LABELS, tenantId) ? TENANT_LABELS[tenantId] : undefined;
  return label === undefined ? tenantId : `${label} (${tenantId})`;
};

// The nav row's items, one per page: the key `activeRoute` maps a hash to,
// the hash the item links to and the label it shows.
const NAV_ITEMS = [
  { key: "overview", hash: "#/", label: "Overview" },
  { key: "architecture", hash: "#/architecture", label: "Architecture" },
  { key: "demo", hash: "#/demo", label: "Demo walkthrough" },
];

// The shared page chrome: the platform header, the navigation row, the main
// container and the footer every page renders, with the page's content
// inside the container. `route` is the active nav item's key.
function Shell({ route, children }) {
  return (
    <>
      <header className="top-bar">
        <span className="platform-label">Gears / Examples / Event Broker</span>
      </header>
      <nav className="page-nav" aria-label="Pages">
        {NAV_ITEMS.map((item) => (
          <a
            key={item.key}
            href={item.hash}
            className={item.key === route ? "page-nav-item page-nav-active" : "page-nav-item"}
            aria-current={item.key === route ? "page" : undefined}
          >
            {item.label}
          </a>
        ))}
      </nav>
      <main>{children}</main>
      <footer>
        <p>
          Powered by Gears ·{" "}
          <a href="https://github.com/constructorfabric/gears-rust">Source code</a>
        </p>
      </footer>
    </>
  );
}

// The signed-in page: the example's introduction, the user context row and
// the four primary sections, inside the shared shell. It renders the
// per-section view `Page` hands out - each section takes its own slice as
// its `view` prop and cannot render a sibling's field; text only, no raw
// HTML. `route` is the active nav item's key, handed in by the entry.
export function App({ view, onSubmit, onSignOut, route }) {
  return (
    <Shell route={route}>
      <section className="intro">
        <h1>Event Broker</h1>
        <p className="subtitle">Secure, event-driven applications with Gears.</p>
        <p className="example-label">Expense reports · Interactive example</p>
      </section>
      <div className="user-context">
        <span className="user-name">{view.user.name}</span>
        {view.user.tenantId !== null && (
          <span className="user-tenant">{tenantDisplay(view.user.tenantId)}</span>
        )}
        <button type="button" onClick={onSignOut}>
          Sign out
        </button>
      </div>
      <SubmitReport view={view.form} onSubmit={onSubmit} />
      <MyReports view={view.myReports} />
      <TenantActivity view={view.activity} />
      <EventStream view={view.completions} />
    </Shell>
  );
}

// The route seam: maps a location hash to the page root component. The two
// info pages answer their hash; every other hash (including empty and
// unknown) is the operational page.
export function pageRoot(hash) {
  if (hash === "#/architecture") {
    return ArchitecturePage;
  }
  if (hash === "#/demo") {
    return DemoWalkthroughPage;
  }
  return App;
}

// The active nav item for a location hash: the same three keys `pageRoot`
// maps; every other hash (including empty and unknown) is the overview.
export function activeRoute(hash) {
  if (hash === "#/architecture") {
    return "architecture";
  }
  if (hash === "#/demo") {
    return "demo";
  }
  return "overview";
}

// The form takes dollars; the api's wire and the event payloads stay integer
// cents.
const DOLLARS = /^\d+(\.\d{1,2})?$/;

// The two raw form inputs, as the submit path takes them: integer cents, or
// the refusal whose notice the section shows. The raw string is checked, not
// the rounded number.
export function formSubmission(travel, meals) {
  if (!DOLLARS.test(travel) || !DOLLARS.test(meals)) {
    return {
      accepted: false,
      notice: "Enter amounts with at most two decimals ($1.20)",
    };
  }
  return {
    accepted: true,
    travelCents: Math.round(Number(travel) * 100),
    mealsCents: Math.round(Number(meals) * 100),
  };
}

function SubmitReport({ view, onSubmit }) {
  const [refusal, setRefusal] = useState(null);
  const submit = (event) => {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    const submission = formSubmission(form.get("travel_cents"), form.get("meals_cents"));
    if (!submission.accepted) {
      setRefusal(submission.notice);
      return;
    }
    setRefusal(null);
    onSubmit(submission.travelCents, submission.mealsCents);
  };
  const notice = refusal ?? view.notice;
  return (
    <section>
      <h2>Submit an expense report</h2>
      <p className="hint">Publishes a ReportRequested event for asynchronous processing.</p>
      <form onSubmit={submit}>
        <label>
          Travel ($)
          <input name="travel_cents" type="number" min="0.01" max="10000" step="0.01" required />
        </label>
        <label>
          Meals ($)
          <input name="meals_cents" type="number" min="0.01" max="10000" step="0.01" required />
        </label>
        <button type="submit">Submit report</button>
      </form>
      {notice !== null && <p>{notice}</p>}
    </section>
  );
}

// The cards' amounts in dollars; the api's wire stays integer cents.
const dollars = (cents) => `$${(cents / 100).toFixed(2)}`;

// The compact visible time `HH:MM:SS UTC`; the full ISO stays on the `time`
// element's `dateTime`, precision included. A value that does not parse
// renders no visible time text; the raw value stays on `dateTime`.
const compactTime = (iso) => {
  const at = new Date(iso);
  if (Number.isNaN(at.getTime())) {
    return "";
  }
  const part = (n) => String(n).padStart(2, "0");
  return `${part(at.getUTCHours())}:${part(at.getUTCMinutes())}:${part(at.getUTCSeconds())} UTC`;
};

// Copies an event id to the clipboard; the page runs on http://127.0.0.1, a
// secure context, and a refusal leaves the id selectable in the row.
const copyEventId = (eventId) => {
  navigator.clipboard?.writeText(eventId).catch(() => {});
};

function Cards({ cards }) {
  if (cards === null) {
    return <p>Loading</p>;
  }
  if (cards.length === 0) {
    return <p>No reports yet</p>;
  }
  return (
    <ul className="cards">
      {cards.map((card) => (
        <li key={card.report_id}>
          <strong className="total">{dollars(card.total_cents)}</strong>
          <span className="amounts">
            {`Travel ${dollars(card.travel_cents)} · Meals ${dollars(card.meals_cents)}`}
          </span>
          <time dateTime={card.completed_at}>{compactTime(card.completed_at)}</time>
        </li>
      ))}
    </ul>
  );
}

// The stream-fed sections' connection indicator: a dot and the state's
// label, driven by the value the page derives from its reducers. A section
// without a connection (the signed-out view) renders none.
const CONNECTION_LABELS = {
  connecting: "Connecting",
  live: "Live",
  reconnecting: "Reconnecting",
  unavailable: "Unavailable",
};

function Connection({ state }) {
  const label = state === null || state === undefined ? undefined : CONNECTION_LABELS[state];
  if (label === undefined) {
    return null;
  }
  return <span className={`connection connection-${state}`}>{label}</span>;
}

const MY_REPORTS_DETAILS = [
  "The Reports API exposes an SSE feed for user-specific notifications. A " +
    "ReportReady event signals that a report is available without exposing its " +
    "financial data. The application retrieves the report through the API, " +
    "which enforces ownership on every read.",
  "This pattern allows applications and embedded UI plugins to consume private " +
    "notifications while retaining application-level authorization over " +
    "business data.",
];

function MyReports({ view }) {
  return (
    <section>
      <h2>My reports <Connection state={view.connection} /></h2>
      <div className="chips">
        <span className="chip">User-scoped</span>
        <span className="chip">Service API · SSE</span>
      </div>
      <p>Private report data, accessible only to its owner.</p>
      <Cards cards={view.cards} />
      <details>
        <summary>How it works</summary>
        {MY_REPORTS_DETAILS.map((text) => (
          <p key={text}>{text}</p>
        ))}
      </details>
    </section>
  );
}

const TENANT_ACTIVITY_DETAILS = [
  "The initial count is retrieved from the Reports API. Subsequent updates " +
    "arrive directly from the Event Broker. Platform authorization restricts " +
    "event delivery to the authenticated user's tenant, without exposing " +
    "individual reports or expense amounts.",
  "Once initialized, this section continues receiving updates independently of " +
    "the Reports API.",
  "The same consumption pattern can be used by independently developed UI " +
    "plugins with appropriate broker-scoped credentials, without requiring an " +
    "application-specific API integration.",
];

function TenantActivity({ view }) {
  return (
    <section>
      <h2>Tenant activity <Connection state={view.connection} /></h2>
      <div className="chips">
        <span className="chip">Tenant-scoped</span>
        <span className="chip">Direct Broker · SSE</span>
      </div>
      <p>Shared activity without exposing private report data.</p>
      {view.count === null ? (
        <p>Loading</p>
      ) : (
        <p className="count">
          <span className="count-value">{view.count}</span>
          <span className="count-label">Reports completed</span>
        </p>
      )}
      <details>
        <summary>How it works</summary>
        {TENANT_ACTIVITY_DETAILS.map((text) => (
          <p key={text}>{text}</p>
        ))}
      </details>
    </section>
  );
}

const EVENT_STREAM_DETAILS = [
  "The browser acts as a native Event Broker consumer, with its own consumer " +
    "group, event filter and locally persisted checkpoint.",
  "On reconnection, consumption resumes from the last processed offset. If the " +
    "checkpoint is no longer available, the consumer falls back to the earliest " +
    "retained event.",
  "No application API or application-specific service role is required for " +
    "event consumption.",
];

// The completions as the broker's SSE delivers them, newest first. The
// subscription is filtered to the Completed type, so the row's label is the
// one event type this stream carries.
function Completions({ completions }) {
  if (completions.length === 0) {
    return <p>No completions yet</p>;
  }
  return (
    <ul className="events">
      {completions.map((completion) => (
        <li key={completion.event_id}>
          <span className="event-type">ReportCompleted</span>
          <code className="event-id">{completion.event_id}</code>
          <button
            type="button"
            className="copy-event-id"
            onClick={() => copyEventId(completion.event_id)}
          >
            Copy
          </button>
          <time dateTime={completion.occurred_at}>{compactTime(completion.occurred_at)}</time>
        </li>
      ))}
    </ul>
  );
}

function EventStream({ view }) {
  return (
    <section>
      <h2>Event stream <Connection state={view.connection} /></h2>
      <div className="chips">
        <span className="chip">Tenant-scoped</span>
        <span className="chip">Direct Broker · SSE</span>
      </div>
      <p>Completion events delivered directly to the browser.</p>
      <Completions completions={view.completions} />
      <details>
        <summary>How it works</summary>
        {EVENT_STREAM_DETAILS.map((text) => (
          <p key={text}>{text}</p>
        ))}
      </details>
    </section>
  );
}

// The info pages' page content: the page heading and the moved section's
// content, inside the shared shell. No user context row: the info pages
// render without sign-in. `route` is the page's own nav item key.
function InfoPage({ pageClass, title, route, children }) {
  return (
    <Shell route={route}>
      <section className={`info-page ${pageClass}`}>
        <h1>{title}</h1>
        {children}
      </section>
    </Shell>
  );
}

function ArchitectureDiagram() {
  return (
    <svg
      className="architecture-diagram"
      viewBox="0 0 960 812"
      role="img"
      aria-labelledby="architecture-title"
      aria-describedby="architecture-description"
    >
      <title id="architecture-title">Report event flow</title>
      <desc id="architecture-description">{ARCHITECTURE_DESCRIPTION}</desc>
      <defs>
        <marker id="architecture-arrow" markerWidth="7" markerHeight="7" refX="7" refY="3.5" orient="auto">
          <path d="M0 0 L7 3.5 L0 7 Z" fill="context-stroke" />
        </marker>
      </defs>

      <rect className="band" x="15" y="6" width="930" height="96" rx="8" />
      <text className="label" x="30" y="28">Browser</text>
      <rect className="box" x="29" y="40" width="224" height="53" rx="5" />
      <text className="label" x="141" y="61" textAnchor="middle">Submit report</text>
      <text className="flow-label" x="141" y="81" textAnchor="middle">POST /reports/v1/reports</text>
      <rect className="box" x="273" y="40" width="396" height="53" rx="5" />
      <text className="label" x="471" y="61" textAnchor="middle">My reports</text>
      <text className="kind" x="471" y="81" textAnchor="middle">Report owner</text>
      <rect className="box" x="685" y="40" width="246" height="53" rx="5" />
      <text className="label" x="808" y="61" textAnchor="middle">Tenant activity &amp; Event stream</text>
      <text className="kind" x="808" y="81" textAnchor="middle">Tenant members</text>

      <rect className="box api" x="15" y="209" width="625" height="68" rx="7" />
      <text className="node-title" x="342" y="237" textAnchor="middle">Reports API</text>
      <text className="kind" x="342" y="258" textAnchor="middle">Enforces scope on report reads</text>
      <rect className="box" x="686" y="209" width="219" height="68" rx="7" />
      <text className="label" x="795" y="237" textAnchor="middle">Authorization resolver / PDP</text>
      <text className="kind" x="795" y="258" textAnchor="middle">Evaluates policy</text>

      <rect className="box broker" x="15" y="344" width="930" height="66" rx="7" />
      <text className="node-title" x="480" y="373" textAnchor="middle">Gears Event Broker</text>
      <text className="kind" x="480" y="395" textAnchor="middle">Retained event log · Policy enforcement · Consumer groups · Replay</text>

      <rect className="band" x="15" y="478" width="930" height="320" rx="8" />
      <text className="label" x="30" y="501">Application processing</text>
      <rect className="box" x="30" y="516" width="328" height="154" rx="6" />
      <text className="label" x="46" y="540">Consumer group per tenant</text>
      <text className="kind" x="46" y="560">Worker replicas</text>
      <rect className="replica" x="46" y="574" width="140" height="33" rx="4" />
      <text className="label" x="116" y="595" textAnchor="middle">Worker 1</text>
      <rect className="replica" x="203" y="574" width="139" height="33" rx="4" />
      <text className="label" x="272" y="595" textAnchor="middle">Worker 2</text>
      <text className="kind" x="46" y="630">One replica per partition at a time</text>
      <text className="kind" x="46" y="650">Requests go to the assigned replica</text>

      <rect className="box" x="462" y="516" width="288" height="144" rx="6" />
      <text className="label" x="478" y="540">One DB transaction</text>
      <text className="operation" x="478" y="571">Store report data</text>
      <text className="operation" x="478" y="597">Commit consumer offset</text>
      <text className="operation" x="478" y="623">Enqueue both outbox entries</text>
      <rect className="box" x="462" y="714" width="288" height="62" rx="6" />
      <text className="label" x="478" y="741">Worker SDK outbox publisher</text>
      <text className="kind" x="478" y="761">Reads committed outbox rows</text>

      <g className="architecture-edge submission application-line">
        <path className="architecture-line application-line" d="M54 93 V209" />
        <text className="kind" x="67" y="197">Submit amounts</text>
      </g>
      <g className="architecture-edge ready-notification private-line">
        <path className="architecture-line private-line" d="M299 209 V93" />
        <text className="scope" x="286" y="120" textAnchor="end">Private · owner-scoped SSE</text>
        <text className="flow-label" x="286" y="143" textAnchor="end">report_ready</text>
        <text className="flow-label" x="286" y="163" textAnchor="end">/reports/v1/feed</text>
        <text className="kind" x="286" y="184" textAnchor="end">Report ID only</text>
      </g>
      <g className="architecture-edge retrieve-report application-line">
        <path className="architecture-line application-line" d="M620 93 V209" />
        <text className="scope" x="605" y="132" textAnchor="end">Authorized report read</text>
        <text className="flow-label" x="605" y="155" textAnchor="end">{"GET /reports/v1/reports/{report_id}"}</text>
        <text className="kind" x="605" y="177" textAnchor="end">Returns private report data</text>
      </g>
      <g className="architecture-edge publish-request application-line">
        <path className="architecture-line application-line" d="M192 277 V344" />
        <text className="kind" x="207" y="302">Publish request</text>
        <text className="flow-label" x="207" y="324">ReportRequested</text>
      </g>
      <g className="architecture-edge deliver-ready private-line">
        <path className="architecture-line private-line" d="M469 344 V277" />
        <text className="kind" x="484" y="302">Deliver to Reports API</text>
        <text className="flow-label" x="484" y="324">ReportReady</text>
      </g>
      <g className="architecture-edge deliver-completed tenant-line">
        <path className="architecture-line tenant-line" d="M922 344 V93" />
        <text className="scope" x="904" y="132" textAnchor="end">Tenant-wide · direct SSE</text>
        <text className="flow-label" x="904" y="155" textAnchor="end">ReportCompleted</text>
        <text className="flow-label" x="904" y="177" textAnchor="end">/event-broker/v1/events:sse</text>
      </g>
      <g className="architecture-edge evaluate-reads policy-line">
        <path className="architecture-line policy-line" d="M640 245 H686" />
        <text className="kind" x="624" y="232" textAnchor="end">Evaluate reads</text>
        <text className="kind" x="624" y="256" textAnchor="end">Get, list and count</text>
      </g>
      <g className="architecture-edge evaluate-scope policy-line">
        <path className="architecture-line policy-line" d="M793 344 V277" />
        <text className="kind" x="779" y="301" textAnchor="end">Evaluate publish</text>
        <text className="kind" x="779" y="323" textAnchor="end">and consumer scope</text>
      </g>

      <g className="architecture-edge consume-request application-line">
        <path className="architecture-line application-line" d="M242 410 V516" />
        <text className="kind" x="257" y="437">Route to assigned replica</text>
        <text className="flow-label" x="257" y="459">ReportRequested</text>
      </g>
      <g className="architecture-edge write-results application-line">
        <path className="architecture-line application-line" d="M358 592 H462" />
        <text className="kind" x="410" y="581" textAnchor="middle">Atomic commit</text>
      </g>
      <g className="architecture-edge wake-outbox application-line">
        <path className="architecture-line application-line" d="M606 660 V714" />
        <text className="kind" x="621" y="691">Wake after commit</text>
      </g>
      <g className="architecture-edge publish-results application-line">
        <path className="architecture-line application-line" d="M750 745 H922 V410" />
        <text className="kind" x="903" y="438" textAnchor="end">Publish committed results</text>
        <text className="flow-label" x="741" y="460" textAnchor="end">ReportReady</text>
        <text className="flow-label" x="903" y="460" textAnchor="end">ReportCompleted</text>
      </g>
    </svg>
  );
}

function ArchitectureLegend() {
  return (
    <ul className="architecture-legend" aria-label="Connector legend">
      {[
        ["application-line", "Application calls, processing and persistence"],
        ["private-line", "Private delivery"],
        ["tenant-line", "Direct tenant-wide delivery"],
        ["policy-line", "Policy evaluation"],
      ].map(([style, label]) => (
        <li key={style}>
          <svg width="32" height="10" aria-hidden="true">
            <line className={`architecture-line ${style}`} x1="1" x2="31" y1="5" y2="5" />
          </svg>
          {label}
        </li>
      ))}
    </ul>
  );
}

function ArchitectureSequence() {
  return (
    <ol className="architecture-mobile" aria-label="Report event flow">
      <li>
        <h2>Submit report</h2>
        <p>The browser sends the amounts with <code>POST /reports/v1/reports</code>.</p>
      </li>
      <li>
        <h2>Reports API</h2>
        <p>
          Publishes <code>ReportRequested</code>. For get, list and count it
          requests policy evaluation from the Authorization resolver / PDP and
          enforces the scope on its reads.
        </p>
      </li>
      <li>
        <h2>Gears Event Broker</h2>
        <p>Retained event log · Policy enforcement · Consumer groups · Replay</p>
        <p>
          Requests policy evaluation from the Authorization resolver / PDP for
          publishing and consumer scope, then enforces the decision. Replays
          events from a retained broker sequence.
        </p>
      </li>
      <li>
        <h2>Application processing</h2>
        <p>
          Two replicas share one consumer group per tenant. A partition is
          assigned to one replica at a time. The broker delivers each
          {" "}<code>ReportRequested</code> to its partition’s assigned replica.
        </p>
      </li>
      <li>
        <h2>One DB transaction</h2>
        <p>
          The worker stores report data, commits the consumer offset and
          enqueues <code>ReportReady</code> and <code>ReportCompleted</code> in
          the outbox.
        </p>
      </li>
      <li>
        <h2>Worker SDK outbox publisher</h2>
        <p>
          The worker wakes the publisher after commit. The publisher sends both
          committed results to the broker.
        </p>
      </li>
      <li>
        <h2>Delivery</h2>
        <div className="architecture-delivery private-delivery">
          <h3>Private · owner-scoped SSE</h3>
          <p>The broker sends <code>ReportReady</code> to the Reports API.</p>
          <p>
            <strong>My reports</strong> receives <code>report_ready</code> with
            only the report ID on <code>/reports/v1/feed</code>.
          </p>
          <p>
            The browser sends <code>{"GET /reports/v1/reports/{report_id}"}</code> to the
            Reports API for authorized access to private report data.
          </p>
        </div>
        <div className="architecture-delivery tenant-delivery">
          <h3>Tenant-wide · direct SSE</h3>
          <p>The broker delivers <code>ReportCompleted</code> on <code>/event-broker/v1/events:sse</code>.</p>
        </div>
      </li>
    </ol>
  );
}

function ArchitectureComparison() {
  return (
    <>
      <table className="architecture-comparison" aria-describedby="architecture-count-note">
        <caption>Browser delivery paths</caption>
        <thead>
          <tr>
            <th scope="col">Property</th>
            <th scope="col">Application-mediated</th>
            <th scope="col">Direct broker</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <th scope="row">UI sections</th>
            <td>My reports</td>
            <td>Tenant activity, Event stream</td>
          </tr>
          <tr>
            <th scope="row">Broker event</th>
            <td><code>ReportReady</code></td>
            <td><code>ReportCompleted</code></td>
          </tr>
          <tr>
            <th scope="row">Visibility</th>
            <td>Report owner</td>
            <td>Tenant members</td>
          </tr>
          <tr>
            <th scope="row">Transport</th>
            <td>Reports API SSE</td>
            <td>Event Broker SSE</td>
          </tr>
          <tr>
            <th scope="row">Business data</th>
            <td>Authorized REST retrieval</td>
            <td>Not included in the event</td>
          </tr>
          <tr>
            <th scope="row">Authorization enforcement</th>
            <td>Broker and application</td>
            <td>Broker</td>
          </tr>
          <tr>
            <th scope="row">Application API dependency</th>
            <td>Required</td>
            <td>Live updates independent<sup>*</sup></td>
          </tr>
        </tbody>
      </table>
      <p id="architecture-count-note" className="architecture-caption">
        * The Reports API supplies the initial tenant count and refreshes it
        after a fallback replay catches up. Subsequent live event delivery goes
        directly from the broker to the browser.
      </p>
      <p className="architecture-caption">
        Tenant activity and Event stream are two views of the same direct broker
        subscription. The Reports API feed also emits tenant-scoped
        {" "}<code>report_completed</code> metadata.
      </p>
    </>
  );
}

export function ArchitecturePage() {
  return (
    <InfoPage pageClass="architecture" title="Architecture" route="architecture">
      <div className="architecture-desktop">
        <div className="architecture-figure">
          <ArchitectureDiagram />
        </div>
        <ArchitectureLegend />
      </div>
      <ArchitectureSequence />
      <p className="architecture-caption">
        <code>ReportRequested</code>, <code>ReportReady</code> and
        {" "}<code>ReportCompleted</code> are registered broker event types.
        The Reports API sends <code>report_ready</code> and
        {" "}<code>report_completed</code> as SSE frames.
      </p>
      <ArchitectureComparison />
    </InfoPage>
  );
}

const ARCHITECTURE_DESCRIPTION =
  "The browser submits report amounts with POST /reports/v1/reports. " +
  "The Reports API publishes ReportRequested. The broker retains the event log for replay from a retained sequence. " +
  "The broker requests policy evaluation from the Authorization resolver / PDP for publishing and consumer scope and enforces the decision. " +
  "The Reports API requests evaluation for get, list and count, then enforces the scope on its reads. " +
  "Application processing uses one consumer group per tenant shared by two replicas. A partition is assigned to one replica at a time, and each request goes to its partition’s assigned replica. " +
  "In one DB transaction the worker stores report data, commits the consumer offset and enqueues ReportReady and ReportCompleted. " +
  "After commit the worker wakes the SDK outbox publisher, which publishes the committed results to the broker. " +
  "The broker delivers ReportReady to the Reports API. My reports receives report_ready with the report ID on the private, owner-scoped SSE feed at /reports/v1/feed. " +
  "The browser requests GET /reports/v1/reports/{report_id} from the Reports API for authorized access to private report data. " +
  "The broker sends ReportCompleted directly to tenant members on /event-broker/v1/events:sse. The event carries no private report fields.";

// The Demo walkthrough page at #/demo: three walkthrough scenarios whose
// commands and expected observations were verified against the example's own
// Compose stack, the demo helpers in deploy/compose/demo and the README. The
// publish blocks below are the publish path of deploy/compose/demo/auto.sh
// (action_publish_event) reduced to one command, run from deploy/compose;
// the service names are the ones deploy/compose/compose.yaml defines.
const WALKTHROUGH_PUBLISH_COMMAND = `ID=$(cat /proc/sys/kernel/random/uuid)
TOKEN=$(sed -n 's/^ALICE_PASSWORD=//p' .env | tr -d '\\n' | curl -fsS --cacert .certs/ca.pem \\
  -d grant_type=password -d client_id=reports-cli --data-urlencode "username=alice" \\
  --data-urlencode password@- \\
  https://localhost:8443/realms/expense-reports/protocol/openid-connect/token \\
  | jq -r .access_token)
curl -sS -o /dev/null -w '%{http_code}\\n' -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d '{"id":"'$ID'","type":"gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~","subject_tenant":"a0000000-0000-4000-8000-000000000001","source":"expense-reports-demo","subject":"'$ID'","subject_type":"gts.fabrikam.finance.reports.report.v1~","subject_owner":"11000000-0000-4000-8000-000000000001","occurred_at":"'$(date -u +%Y-%m-%dT%H:%M:%SZ)'","data":{"travel_cents":3000,"meals_cents":500}}' http://127.0.0.1:8080/event-broker/v1/events`;

const WALKTHROUGH_PUBLISH_BLOCK = `cd examples/event-broker-expense-reports/deploy/compose

# stop the Reports API
docker compose stop reports-api

# one report request straight into the broker, as alice
${WALKTHROUGH_PUBLISH_COMMAND}`;

const WALKTHROUGH_REPUBLISH_BLOCK = `cd examples/event-broker-expense-reports/deploy/compose

# one report request straight into the broker, as alice (the Reports API is running)
${WALKTHROUGH_PUBLISH_COMMAND}`;

const WALKTHROUGH_RESTORE_BLOCK = `docker compose start reports-api`;

const WALKTHROUGH_OBSERVATION_TABLE = [
  ["User", "Private report", "Tenant activity", "Completion event"],
  ["Alice", "Visible", "Updated", "Received"],
  ["Bob", "Not visible", "Updated", "Received"],
  ["Cara", "Not visible", "Unchanged", "Not received"],
];

const WALKTHROUGH_EXPLANATION =
  "The application protects private business data, while the platform " +
  "controls event delivery according to the authenticated identity and " +
  "authorization policy.";

const WALKTHROUGH_OUTAGE_OBSERVATIONS = [
  "Requests to the Reports API no longer get an answer: the haproxy edge has " +
    "no reports-api to route to, so submitting a report shows the page's " +
    "no-answer notice and My reports stops receiving updates.",
  "The direct broker subscription stays connected. The browser reads the " +
    "event-broker service through the haproxy edge's /event-broker/ path, " +
    "which does not depend on the reports-api service.",
  "The reports-worker services keep processing: they consume the report " +
    "request from the event-broker and commit the report and its events " +
    "themselves. The ReportCompleted event reaches the open browser " +
    "subscription, so Tenant activity advances and the Event stream gains a row.",
  "The policy, cluster and postgres services keep running throughout; the " +
    "step stops only the reports-api service.",
];


// One walkthrough command block: the copy affordance hands the block's text
// to the clipboard unchanged; the button's label states the outcome (Copied,
// or Copy failed on a rejected write) as a state flag, with no timed revert.
const COPY_LABELS = { copied: "Copied", failed: "Copy failed" };

function CommandBlock({ command }) {
  const [copyState, setCopyState] = useState(null);
  const copy = () => {
    const write = navigator.clipboard?.writeText(command);
    if (write && typeof write.then === "function") {
      write.then(
        () => setCopyState("copied"),
        () => setCopyState("failed"),
      );
    } else {
      setCopyState("failed");
    }
  };
  return (
    <div className="command-block">
      <pre>
        <code>{command}</code>
      </pre>
      <button type="button" className="command-copy" onClick={copy}>
        {copyState === null ? "Copy" : COPY_LABELS[copyState]}
      </button>
    </div>
  );
}

export function DemoWalkthroughPage() {
  return (
    <InfoPage pageClass="demo-walkthrough" title="Demo walkthrough" route="demo">
      <p>
        The scenarios below run against the Compose stack in
        deploy/compose, started with deploy/compose/run.sh. The example
        provides three users: alice and bob in Tenant A, cara in Tenant B;
        their passwords are in deploy/compose/.env under ALICE_PASSWORD,
        BOB_PASSWORD and CARA_PASSWORD.
      </p>

      <div className="scenario">
        <h3>User privacy and tenant isolation</h3>
        <h4>Objective</h4>
        <p className="scenario-objective">
          One report seen from three perspectives shows user-private data and
          tenant-scoped delivery.
        </p>
        <h4>Steps</h4>
        <ol className="scenario-steps">
          <li>
            Sign in as alice in a separate browser profile or isolated
            session, following the README's demo steps and Keycloak's session
            behavior: one browser profile holds one sign-in.
          </li>
          <li>
            Submit an expense report as alice on the page at
            http://127.0.0.1:8080, then observe the page.
          </li>
          <li>Repeat the sign-in and the submit as bob and then as cara, one profile each.</li>
        </ol>
        <h4>Expected observations</h4>
        <div className="scenario-observations">
          <table>
            <thead>
              <tr>{WALKTHROUGH_OBSERVATION_TABLE[0].map((cell) => <th key={cell}>{cell}</th>)}</tr>
            </thead>
            <tbody>
              {WALKTHROUGH_OBSERVATION_TABLE.slice(1).map((row) => (
                <tr key={row[0]}>
                  {row.map((cell) => (
                    <td key={cell}>{cell}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <h4>What this demonstrates</h4>
        <p className="scenario-what">{WALKTHROUGH_EXPLANATION}</p>
      </div>

      <div className="scenario">
        <h3>Independent event delivery</h3>
        <h4>Objective</h4>
        <p className="scenario-objective">
          The direct broker subscription keeps delivering while the Reports
          API is down.
        </p>
        <h4>Prerequisites</h4>
        <p className="scenario-prerequisites">
          The page is signed in and loaded before the Reports API stops, so
          the initial snapshot (My reports and the Tenant activity count) is
          loaded from the api, and the browser's direct broker subscription
          is open. The workers drain a submitted report in about a second,
          so a completion published during the outage needs a request that
          does not go through the api: the example's own direct publish path.
        </p>
        <h4>Steps</h4>
        <ol className="scenario-steps">
          <li>
            Stop the Reports API with the publish block's{" "}
            <code>docker compose stop reports-api</code> command.
          </li>
          <li>
            Run the following block while you watch the page. The publish
            command answers 202.
          </li>
          <li>
            When you are done, restore the normal deployment state with the
            restore block. The Reports API recovers with its existing
            reconnection behavior: its feed reconnects, and the report
            published during the outage is readable like any other, at
            /reports/v1/reports/&lt;id&gt; with the subject id of the
            published request.
          </li>
        </ol>
        <CommandBlock command={WALKTHROUGH_PUBLISH_BLOCK} />
        <CommandBlock command={WALKTHROUGH_RESTORE_BLOCK} />
        <h4>Expected observations</h4>
        <div className="scenario-observations">
          <ul>
            {WALKTHROUGH_OUTAGE_OBSERVATIONS.map((text) => (
              <li key={text}>{text}</li>
            ))}
          </ul>
        </div>
        <h4>What this demonstrates</h4>
        <p className="scenario-what">
          The direct broker subscription delivers events independently of the
          application api.
        </p>
      </div>

      <div className="scenario">
        <h3>Disconnect and resume</h3>
        <h4>Objective</h4>
        <p className="scenario-objective">
          Consumption resumes from the browser's persisted checkpoint.
        </p>
        <h4>Prerequisites</h4>
        <p className="scenario-prerequisites">
          The browser persists its consumption state in localStorage, keyed
          by the signed-in user: the Reports API feed cursor under{" "}
          <code>expense-reports.feed.&lt;sub&gt;</code> and the direct broker
          subscription's checkpoint under{" "}
          <code>expense-reports.broker-feed.&lt;sub&gt;</code>. Sign in and
          let the Event stream receive completions, so both keys exist.
        </p>
        <h4>Steps</h4>
        <ol className="scenario-steps">
          <li>
            Reload the page, or interrupt the stream and let it reconnect.
            The new visit creates its own consumer group and subscription and
            seeks the stored offset.
          </li>
          <li>
            Publish one more completion by running the following block with
            the Reports API restored.
          </li>
        </ol>
        <CommandBlock command={WALKTHROUGH_REPUBLISH_BLOCK} />
        <h4>Expected observations</h4>
        <div className="scenario-observations">
          <ul>
            <li>
              Consumption resumes after the last delivered event: already
              delivered events are not replayed.
            </li>
            <li>The api seeds the Tenant activity count once on the first load.</li>
            <li>
              The new completion arrives in the Event stream with an event id
              after the stored checkpoint's.
            </li>
            <li>
              A first-time subscription has no stored checkpoint and seeks{" "}
              <code>latest</code>: it receives the completions published from
              that moment on, not the retained history.
            </li>
          </ul>
        </div>
        <h4>What this demonstrates</h4>
        <p className="scenario-what">
          Consumption resumes from the persisted checkpoint; a first-time
          subscription has no checkpoint to resume from.
        </p>
      </div>

      <p>
        The interactive steps are in the README's demo guide and in
        deploy/compose/demo/manual.sh. The page has no manual offset
        manipulation or replay controls.
      </p>
    </InfoPage>
  );
}
