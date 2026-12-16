import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, test, vi } from "vitest";

// The clipboard test walks the demo page's element tree and executes the
// page's components outside a renderer, so useState is a plain value holder
// here: no test sets component state, the static renders never depended on
// it, and the click handlers stay real.
vi.mock("react", async (importOriginal) => {
  const actual = await importOriginal();
  return { ...actual, useState: (initial) => [initial ?? null, () => {}] };
});
import { App, activeRoute, formSubmission, pageRoot } from "./App.jsx";

const ignore = () => {};

const TENANT = "a0000000-0000-4000-8000-000000000001";

// The user-context row's markup, from its opening tag to its content's end.
// The row terminator is searched from the row's own start, so a preceding
// block element cannot cut the slice short.
const userRowOf = (markup) => {
  const start = markup.indexOf('<div class="user-context">');
  return markup.slice(start, markup.indexOf("</div", start));
};

// Colloquial wordings the page's text must never carry; the markup test
// asserts their absence.
const BANNED = [
  "rides the",
  "Yours alone",
  "purest form",
  "without leaking anything",
  "straight from the event log",
  "No API account involved",
];

// The two info pages' whole rendered markup, pinned below and asserted
// byte-exact in the route tests: SVG attributes render kebab-cased, and
// each page carries the shared chrome (top bar, navigation, heading,
// section, footer) with no user-context row. The static renderer escapes
// ' as &#x27;, " as &quot; and < as &lt; in text nodes.
const DEMO_WALKTHROUGH_PAGE_MARKUP = [
  '<header class="top-bar"><span class="platform-label">Gears / Examples / Event Broker</span></header><nav class="page-nav" aria-label="Pages"><a href="#/" class="page-nav-item">Overview</a><a href="#/architecture" class="page-nav-item">Architecture</a><a href="#/demo" class="page-nav-item page-nav-active" aria-current="page">Demo walkthrough</a></nav><main><section class="info-page demo-walkthrough"><h1>Demo walkthrough</h1><p>The scenarios below run against the Compose stack in deploy/compose, started with deploy/compose/run.sh. The example provides three users: alice and bob in Tenant A, cara in Tenant B; their passwords are in deploy/compose/.env under ALICE_PASSWORD, BOB_PASSWORD and CARA_PASSWORD.</p><div class="scenario"><h3>User privacy and tenant isolation</h3><h4>Objective</h4><p class="scenario-objective">One report seen from three perspectives shows user-private data and tenant-scoped delivery.</p><h4>Steps</h4><ol class="scenario-steps"><li>Sign in as alice in a separate browser profile or isolated session, following the README&#x27;s demo steps and Keycloak&#x27;s session behavior: one browser profile holds one sign-in.</li><li>Submit an expense report as alice on the page at http://127.0.0.1:8080, then observe the page.</li><li>Repeat the sign-in and the submit as bob and then as cara, one profile each.</li></ol><h4>Expected observations</h4><div class="scenario-observations"><table><thead><tr><th>User</th><th>Private report</th><th>Tenant activity</th><th>Completion event</th></tr></thead><tbody><tr><td>Alice</td><td>Visible</td><td>Updated</td><td>Received</td></tr><tr><td>Bob</td><td>Not visible</td><td>Updated</td><td>Received</td></tr><tr><td>Cara</td><td>Not visible</td><td>Unchanged</td><td>Not received</td></tr></tbody></table></div><h4>What this demonstrates</h4><p class="scenario-what">The application protects private business data, while the platform controls event delivery according to the authenticated identity and authorization policy.</p></div><div class="scenario"><h3>Independent event delivery</h3><h4>Objective</h4><p class="scenario-objective">The direct broker subscription keeps delivering while the Reports API is down.</p><h4>Prerequisites</h4><p class="scenario-prerequisites">The page is signed in and loaded before the Reports API stops, so the initial snapshot (My reports and the Tenant activity count) is loaded from the api, and the browser&#x27;s direct broker subscription is open. The workers drain a submitted report in about a second, so a completion published during the outage needs a request that does not go through the api: the example&#x27;s own direct publish path.</p><h4>Steps</h4><ol class="scenario-steps"><li>Stop the Reports API with the publish block&#x27;s <code>docker compose stop reports-api</code> command.</li><li>Run the following block while you watch the page. The publish command answers 202.</li><li>When you are done, restore the normal deployment state with the restore block. The Reports API recovers with its existing reconnection behavior: its feed reconnects, and the report published during the outage is readable like any other, at /reports/v1/reports/&lt;id&gt; with the subject id of the published request.</li></ol><div class="command-block"><pre><code>cd examples/event-broker-expense-reports/deploy/compose',
  '',
  '# stop the Reports API',
  'docker compose stop reports-api',
  '',
  '# one report request straight into the broker, as alice',
  'ID=$(cat /proc/sys/kernel/random/uuid)',
  'TOKEN=$(sed -n &#x27;s/^ALICE_PASSWORD=//p&#x27; .env | tr -d &#x27;\\n&#x27; | curl -fsS --cacert .certs/ca.pem \\',
  '  -d grant_type=password -d client_id=reports-cli --data-urlencode &quot;username=alice&quot; \\',
  '  --data-urlencode password@- \\',
  '  https://localhost:8443/realms/expense-reports/protocol/openid-connect/token \\',
  '  | jq -r .access_token)',
  'curl -sS -o /dev/null -w &#x27;%{http_code}\\n&#x27; -H &quot;Authorization: Bearer $TOKEN&quot; -H &#x27;Content-Type: application/json&#x27; -d &#x27;{&quot;id&quot;:&quot;&#x27;$ID&#x27;&quot;,&quot;type&quot;:&quot;gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~&quot;,&quot;subject_tenant&quot;:&quot;a0000000-0000-4000-8000-000000000001&quot;,&quot;source&quot;:&quot;expense-reports-demo&quot;,&quot;subject&quot;:&quot;&#x27;$ID&#x27;&quot;,&quot;subject_type&quot;:&quot;gts.fabrikam.finance.reports.report.v1~&quot;,&quot;subject_owner&quot;:&quot;11000000-0000-4000-8000-000000000001&quot;,&quot;occurred_at&quot;:&quot;&#x27;$(date -u +%Y-%m-%dT%H:%M:%SZ)&#x27;&quot;,&quot;data&quot;:{&quot;travel_cents&quot;:3000,&quot;meals_cents&quot;:500}}&#x27; http://127.0.0.1:8080/event-broker/v1/events</code></pre><button type="button" class="command-copy">Copy</button></div><div class="command-block"><pre><code>docker compose start reports-api</code></pre><button type="button" class="command-copy">Copy</button></div><h4>Expected observations</h4><div class="scenario-observations"><ul><li>Requests to the Reports API no longer get an answer: the haproxy edge has no reports-api to route to, so submitting a report shows the page&#x27;s no-answer notice and My reports stops receiving updates.</li><li>The direct broker subscription stays connected. The browser reads the event-broker service through the haproxy edge&#x27;s /event-broker/ path, which does not depend on the reports-api service.</li><li>The reports-worker services keep processing: they consume the report request from the event-broker and commit the report and its events themselves. The ReportCompleted event reaches the open browser subscription, so Tenant activity advances and the Event stream gains a row.</li><li>The policy, cluster and postgres services keep running throughout; the step stops only the reports-api service.</li></ul></div><h4>What this demonstrates</h4><p class="scenario-what">The direct broker subscription delivers events independently of the application api.</p></div><div class="scenario"><h3>Disconnect and resume</h3><h4>Objective</h4><p class="scenario-objective">Consumption resumes from the browser&#x27;s persisted checkpoint.</p><h4>Prerequisites</h4><p class="scenario-prerequisites">The browser persists its consumption state in localStorage, keyed by the signed-in user: the Reports API feed cursor under <code>expense-reports.feed.&lt;sub&gt;</code> and the direct broker subscription&#x27;s checkpoint under <code>expense-reports.broker-feed.&lt;sub&gt;</code>. Sign in and let the Event stream receive completions, so both keys exist.</p><h4>Steps</h4><ol class="scenario-steps"><li>Reload the page, or interrupt the stream and let it reconnect. The new visit creates its own consumer group and subscription and seeks the stored offset.</li><li>Publish one more completion by running the following block with the Reports API restored.</li></ol><div class="command-block"><pre><code>cd examples/event-broker-expense-reports/deploy/compose',
  '',
  '# one report request straight into the broker, as alice (the Reports API is running)',
  'ID=$(cat /proc/sys/kernel/random/uuid)',
  'TOKEN=$(sed -n &#x27;s/^ALICE_PASSWORD=//p&#x27; .env | tr -d &#x27;\\n&#x27; | curl -fsS --cacert .certs/ca.pem \\',
  '  -d grant_type=password -d client_id=reports-cli --data-urlencode &quot;username=alice&quot; \\',
  '  --data-urlencode password@- \\',
  '  https://localhost:8443/realms/expense-reports/protocol/openid-connect/token \\',
  '  | jq -r .access_token)',
  'curl -sS -o /dev/null -w &#x27;%{http_code}\\n&#x27; -H &quot;Authorization: Bearer $TOKEN&quot; -H &#x27;Content-Type: application/json&#x27; -d &#x27;{&quot;id&quot;:&quot;&#x27;$ID&#x27;&quot;,&quot;type&quot;:&quot;gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~&quot;,&quot;subject_tenant&quot;:&quot;a0000000-0000-4000-8000-000000000001&quot;,&quot;source&quot;:&quot;expense-reports-demo&quot;,&quot;subject&quot;:&quot;&#x27;$ID&#x27;&quot;,&quot;subject_type&quot;:&quot;gts.fabrikam.finance.reports.report.v1~&quot;,&quot;subject_owner&quot;:&quot;11000000-0000-4000-8000-000000000001&quot;,&quot;occurred_at&quot;:&quot;&#x27;$(date -u +%Y-%m-%dT%H:%M:%SZ)&#x27;&quot;,&quot;data&quot;:{&quot;travel_cents&quot;:3000,&quot;meals_cents&quot;:500}}&#x27; http://127.0.0.1:8080/event-broker/v1/events</code></pre><button type="button" class="command-copy">Copy</button></div><h4>Expected observations</h4><div class="scenario-observations"><ul><li>Consumption resumes after the last delivered event: already delivered events are not replayed.</li><li>The api seeds the Tenant activity count once on the first load.</li><li>The new completion arrives in the Event stream with an event id after the stored checkpoint&#x27;s.</li><li>A first-time subscription has no stored checkpoint and seeks <code>latest</code>: it receives the completions published from that moment on, not the retained history.</li></ul></div><h4>What this demonstrates</h4><p class="scenario-what">Consumption resumes from the persisted checkpoint; a first-time subscription has no checkpoint to resume from.</p></div><p>The interactive steps are in the README&#x27;s demo guide and in deploy/compose/demo/manual.sh. The page has no manual offset manipulation or replay controls.</p></section></main><footer><p>Powered by Gears · <a href="https://github.com/constructorfabric/gears-rust">Source code</a></p></footer>',
].join("\n");

const ARCHITECTURE_PAGE_MARKUP = [
  '<header class="top-bar"><span class="platform-label">Gears / Examples / Event Broker</span></header>',
  '<nav class="page-nav" aria-label="Pages"><a href="#/" class="page-nav-item">Overview</a>',
  '<a href="#/architecture" class="page-nav-item page-nav-active" aria-current="page">Architecture</a>',
  '<a href="#/demo" class="page-nav-item">Demo walkthrough</a></nav><main><section class="info-page architecture">',
  '<h1>Architecture</h1><div class="architecture-desktop"><div class="architecture-figure">',
  '<svg class="architecture-diagram" viewBox="0 0 960 812" role="img" aria-labelledby="architecture-title" aria-describedby="architecture-description">',
  '<title id="architecture-title">Report event flow</title>',
  '<desc id="architecture-description">The browser submits report amounts with POST /reports/v1/reports. The Reports API publishes ReportRequested. The broker retains the event log for replay from a retained sequence. The broker requests policy evaluation from the Authorization resolver / PDP for publishing and consumer scope and enforces the decision. The Reports API requests evaluation for get, list and count, then enforces the scope on its reads. Application processing uses one consumer group per tenant shared by two replicas. A partition is assigned to one replica at a time, and each request goes to its partition’s assigned replica. In one DB transaction the worker stores report data, commits the consumer offset and enqueues ReportReady and ReportCompleted. After commit the worker wakes the SDK outbox publisher, which publishes the committed results to the broker. The broker delivers ReportReady to the Reports API. My reports receives report_ready with the report ID on the private, owner-scoped SSE feed at /reports/v1/feed. The browser requests GET /reports/v1/reports/{report_id} from the Reports API for authorized access to private report data. The broker sends ReportCompleted directly to tenant members on /event-broker/v1/events:sse. The event carries no private report fields.</desc>',
  '<defs><marker id="architecture-arrow" markerWidth="7" markerHeight="7" refX="7" refY="3.5" orient="auto">',
  '<path d="M0 0 L7 3.5 L0 7 Z" fill="context-stroke"></path></marker></defs>',
  '<rect class="band" x="15" y="6" width="930" height="96" rx="8"></rect>',
  '<text class="label" x="30" y="28">Browser</text><rect class="box" x="29" y="40" width="224" height="53" rx="5">',
  '</rect><text class="label" x="141" y="61" text-anchor="middle">Submit report</text>',
  '<text class="flow-label" x="141" y="81" text-anchor="middle">POST /reports/v1/reports</text>',
  '<rect class="box" x="273" y="40" width="396" height="53" rx="5"></rect>',
  '<text class="label" x="471" y="61" text-anchor="middle">My reports</text>',
  '<text class="kind" x="471" y="81" text-anchor="middle">Report owner</text>',
  '<rect class="box" x="685" y="40" width="246" height="53" rx="5"></rect>',
  '<text class="label" x="808" y="61" text-anchor="middle">Tenant activity &amp; Event stream</text>',
  '<text class="kind" x="808" y="81" text-anchor="middle">Tenant members</text>',
  '<rect class="box api" x="15" y="209" width="625" height="68" rx="7"></rect>',
  '<text class="node-title" x="342" y="237" text-anchor="middle">Reports API</text>',
  '<text class="kind" x="342" y="258" text-anchor="middle">Enforces scope on report reads</text>',
  '<rect class="box" x="686" y="209" width="219" height="68" rx="7"></rect>',
  '<text class="label" x="795" y="237" text-anchor="middle">Authorization resolver / PDP</text>',
  '<text class="kind" x="795" y="258" text-anchor="middle">Evaluates policy</text>',
  '<rect class="box broker" x="15" y="344" width="930" height="66" rx="7"></rect>',
  '<text class="node-title" x="480" y="373" text-anchor="middle">Gears Event Broker</text>',
  '<text class="kind" x="480" y="395" text-anchor="middle">Retained event log · Policy enforcement · Consumer groups · Replay</text>',
  '<rect class="band" x="15" y="478" width="930" height="320" rx="8"></rect>',
  '<text class="label" x="30" y="501">Application processing</text>',
  '<rect class="box" x="30" y="516" width="328" height="154" rx="6"></rect>',
  '<text class="label" x="46" y="540">Consumer group per tenant</text>',
  '<text class="kind" x="46" y="560">Worker replicas</text>',
  '<rect class="replica" x="46" y="574" width="140" height="33" rx="4"></rect>',
  '<text class="label" x="116" y="595" text-anchor="middle">Worker 1</text>',
  '<rect class="replica" x="203" y="574" width="139" height="33" rx="4"></rect>',
  '<text class="label" x="272" y="595" text-anchor="middle">Worker 2</text>',
  '<text class="kind" x="46" y="630">One replica per partition at a time</text>',
  '<text class="kind" x="46" y="650">Requests go to the assigned replica</text>',
  '<rect class="box" x="462" y="516" width="288" height="144" rx="6"></rect>',
  '<text class="label" x="478" y="540">One DB transaction</text>',
  '<text class="operation" x="478" y="571">Store report data</text>',
  '<text class="operation" x="478" y="597">Commit consumer offset</text>',
  '<text class="operation" x="478" y="623">Enqueue both outbox entries</text>',
  '<rect class="box" x="462" y="714" width="288" height="62" rx="6"></rect>',
  '<text class="label" x="478" y="741">Worker SDK outbox publisher</text>',
  '<text class="kind" x="478" y="761">Reads committed outbox rows</text>',
  '<g class="architecture-edge submission application-line">',
  '<path class="architecture-line application-line" d="M54 93 V209"></path>',
  '<text class="kind" x="67" y="197">Submit amounts</text></g>',
  '<g class="architecture-edge ready-notification private-line">',
  '<path class="architecture-line private-line" d="M299 209 V93"></path>',
  '<text class="scope" x="286" y="120" text-anchor="end">Private · owner-scoped SSE</text>',
  '<text class="flow-label" x="286" y="143" text-anchor="end">report_ready</text>',
  '<text class="flow-label" x="286" y="163" text-anchor="end">/reports/v1/feed</text>',
  '<text class="kind" x="286" y="184" text-anchor="end">Report ID only</text></g>',
  '<g class="architecture-edge retrieve-report application-line">',
  '<path class="architecture-line application-line" d="M620 93 V209"></path>',
  '<text class="scope" x="605" y="132" text-anchor="end">Authorized report read</text>',
  '<text class="flow-label" x="605" y="155" text-anchor="end">GET /reports/v1/reports/{report_id}</text>',
  '<text class="kind" x="605" y="177" text-anchor="end">Returns private report data</text></g>',
  '<g class="architecture-edge publish-request application-line">',
  '<path class="architecture-line application-line" d="M192 277 V344"></path>',
  '<text class="kind" x="207" y="302">Publish request</text>',
  '<text class="flow-label" x="207" y="324">ReportRequested</text></g>',
  '<g class="architecture-edge deliver-ready private-line">',
  '<path class="architecture-line private-line" d="M469 344 V277"></path>',
  '<text class="kind" x="484" y="302">Deliver to Reports API</text>',
  '<text class="flow-label" x="484" y="324">ReportReady</text></g>',
  '<g class="architecture-edge deliver-completed tenant-line">',
  '<path class="architecture-line tenant-line" d="M922 344 V93"></path>',
  '<text class="scope" x="904" y="132" text-anchor="end">Tenant-wide · direct SSE</text>',
  '<text class="flow-label" x="904" y="155" text-anchor="end">ReportCompleted</text>',
  '<text class="flow-label" x="904" y="177" text-anchor="end">/event-broker/v1/events:sse</text></g>',
  '<g class="architecture-edge evaluate-reads policy-line">',
  '<path class="architecture-line policy-line" d="M640 245 H686"></path>',
  '<text class="kind" x="624" y="232" text-anchor="end">Evaluate reads</text>',
  '<text class="kind" x="624" y="256" text-anchor="end">Get, list and count</text></g>',
  '<g class="architecture-edge evaluate-scope policy-line">',
  '<path class="architecture-line policy-line" d="M793 344 V277"></path>',
  '<text class="kind" x="779" y="301" text-anchor="end">Evaluate publish</text>',
  '<text class="kind" x="779" y="323" text-anchor="end">and consumer scope</text></g>',
  '<g class="architecture-edge consume-request application-line">',
  '<path class="architecture-line application-line" d="M242 410 V516"></path>',
  '<text class="kind" x="257" y="437">Route to assigned replica</text>',
  '<text class="flow-label" x="257" y="459">ReportRequested</text></g>',
  '<g class="architecture-edge write-results application-line">',
  '<path class="architecture-line application-line" d="M358 592 H462"></path>',
  '<text class="kind" x="410" y="581" text-anchor="middle">Atomic commit</text></g>',
  '<g class="architecture-edge wake-outbox application-line">',
  '<path class="architecture-line application-line" d="M606 660 V714"></path>',
  '<text class="kind" x="621" y="691">Wake after commit</text></g>',
  '<g class="architecture-edge publish-results application-line">',
  '<path class="architecture-line application-line" d="M750 745 H922 V410"></path>',
  '<text class="kind" x="903" y="438" text-anchor="end">Publish committed results</text>',
  '<text class="flow-label" x="741" y="460" text-anchor="end">ReportReady</text>',
  '<text class="flow-label" x="903" y="460" text-anchor="end">ReportCompleted</text></g></svg></div>',
  '<ul class="architecture-legend" aria-label="Connector legend"><li><svg width="32" height="10" aria-hidden="true">',
  '<line class="architecture-line application-line" x1="1" x2="31" y1="5" y2="5"></line>',
  '</svg>Application calls, processing and persistence</li><li><svg width="32" height="10" aria-hidden="true">',
  '<line class="architecture-line private-line" x1="1" x2="31" y1="5" y2="5"></line></svg>Private delivery</li><li>',
  '<svg width="32" height="10" aria-hidden="true">',
  '<line class="architecture-line tenant-line" x1="1" x2="31" y1="5" y2="5"></line>',
  '</svg>Direct tenant-wide delivery</li><li><svg width="32" height="10" aria-hidden="true">',
  '<line class="architecture-line policy-line" x1="1" x2="31" y1="5" y2="5"></line></svg>Policy evaluation</li></ul>',
  '</div><ol class="architecture-mobile" aria-label="Report event flow"><li><h2>Submit report</h2>',
  '<p>The browser sends the amounts with <code>POST /reports/v1/reports</code>.</p></li><li><h2>Reports API</h2>',
  '<p>Publishes <code>ReportRequested</code>. For get, list and count it requests policy evaluation from the Authorization resolver / PDP and enforces the scope on its reads.</p>',
  '</li><li><h2>Gears Event Broker</h2><p>Retained event log · Policy enforcement · Consumer groups · Replay</p>',
  '<p>Requests policy evaluation from the Authorization resolver / PDP for publishing and consumer scope, then enforces the decision. Replays events from a retained broker sequence.</p>',
  '</li><li><h2>Application processing</h2>',
  '<p>Two replicas share one consumer group per tenant. A partition is assigned to one replica at a time. The broker delivers each <code>ReportRequested</code> to its partition’s assigned replica.</p>',
  '</li><li><h2>One DB transaction</h2>',
  '<p>The worker stores report data, commits the consumer offset and enqueues <code>ReportReady</code> and <code>ReportCompleted</code> in the outbox.</p>',
  '</li><li><h2>Worker SDK outbox publisher</h2>',
  '<p>The worker wakes the publisher after commit. The publisher sends both committed results to the broker.</p></li>',
  '<li><h2>Delivery</h2><div class="architecture-delivery private-delivery"><h3>Private · owner-scoped SSE</h3>',
  '<p>The broker sends <code>ReportReady</code> to the Reports API.</p><p>',
  '<strong>My reports</strong> receives <code>report_ready</code> with only the report ID on <code>/reports/v1/feed</code>.</p>',
  '<p>The browser sends <code>GET /reports/v1/reports/{report_id}</code> to the Reports API for authorized access to private report data.</p>',
  '</div><div class="architecture-delivery tenant-delivery"><h3>Tenant-wide · direct SSE</h3>',
  '<p>The broker delivers <code>ReportCompleted</code> on <code>/event-broker/v1/events:sse</code>.</p></div></li></ol>',
  '<p class="architecture-caption">',
  '<code>ReportRequested</code>, <code>ReportReady</code> and <code>ReportCompleted</code> are registered broker event types. The Reports API sends <code>report_ready</code> and <code>report_completed</code> as SSE frames.</p>',
  '<table class="architecture-comparison" aria-describedby="architecture-count-note">',
  '<caption>Browser delivery paths</caption><thead><tr><th scope="col">Property</th>',
  '<th scope="col">Application-mediated</th><th scope="col">Direct broker</th></tr></thead><tbody><tr>',
  '<th scope="row">UI sections</th><td>My reports</td><td>Tenant activity, Event stream</td></tr><tr>',
  '<th scope="row">Broker event</th><td><code>ReportReady</code></td><td><code>ReportCompleted</code></td></tr><tr>',
  '<th scope="row">Visibility</th><td>Report owner</td><td>Tenant members</td></tr><tr><th scope="row">Transport</th>',
  '<td>Reports API SSE</td><td>Event Broker SSE</td></tr><tr><th scope="row">Business data</th>',
  '<td>Authorized REST retrieval</td><td>Not included in the event</td></tr><tr>',
  '<th scope="row">Authorization enforcement</th><td>Broker and application</td><td>Broker</td></tr><tr>',
  '<th scope="row">Application API dependency</th><td>Required</td><td>Live updates independent<sup>*</sup></td></tr>',
  '</tbody></table>',
  '<p id="architecture-count-note" class="architecture-caption">* The Reports API supplies the initial tenant count and refreshes it after a fallback replay catches up. Subsequent live event delivery goes directly from the broker to the browser.</p>',
  '<p class="architecture-caption">Tenant activity and Event stream are two views of the same direct broker subscription. The Reports API feed also emits tenant-scoped <code>report_completed</code> metadata.</p>',
  '</section></main><footer>',
  '<p>Powered by Gears · <a href="https://github.com/constructorfabric/gears-rust">Source code</a></p></footer>',
].join("");

describe("App", () => {
  test("the signed-in page shows the platform header, intro, user context and the four primary sections in order", () => {
    const view = {
      user: { name: "alice", tenantId: TENANT },
      form: { notice: null },
      myReports: {
        cards: [
          {
            report_id: "21000000-0000-4000-8000-000000000002",
            travel_cents: 2000,
            meals_cents: 300,
            total_cents: 2300,
            completed_at: "2026-12-03T10:01:00Z",
          },
          {
            report_id: "21000000-0000-4000-8000-000000000001",
            travel_cents: 1500,
            meals_cents: 700,
            total_cents: 2200,
            completed_at: "2026-12-03T09:30:00Z",
          },
        ],
        connection: "live",
      },
      activity: { count: 3, connection: "live" },
      completions: {
        completions: [
          {
            event_id: "31000000-0000-4000-8000-000000000001",
            occurred_at: "2026-12-03T10:00:00Z",
          },
        ],
        connection: "live",
      },
    };

    const markup = renderToStaticMarkup(
      <App view={view} route={activeRoute("#/")} onSubmit={ignore} onSignOut={ignore} />,
    );
    expect(markup).toBe(
      [
        '<header class="top-bar"><span class="platform-label">Gears / Examples / Event Broker</span></header>',
        '<nav class="page-nav" aria-label="Pages"><a href="#/" class="page-nav-item page-nav-active" aria-current="page">Overview</a><a href="#/architecture" class="page-nav-item">Architecture</a><a href="#/demo" class="page-nav-item">Demo walkthrough</a></nav>',
        "<main>",
        '<section class="intro">',
        "<h1>Event Broker</h1>",
        '<p class="subtitle">Secure, event-driven applications with Gears.</p>',
        '<p class="example-label">Expense reports · Interactive example</p>',
        "</section>",
        '<div class="user-context"><span class="user-name">alice</span><span class="user-tenant">Tenant A (a0000000-0000-4000-8000-000000000001)</span><button type="button">Sign out</button></div>',
        "<section>",
        "<h2>Submit an expense report</h2>",
        '<p class="hint">Publishes a ReportRequested event for asynchronous processing.</p>',
        "<form>",
        '<label>Travel ($)<input type="number" min="0.01" max="10000" step="0.01" required="" name="travel_cents"/></label>',
        '<label>Meals ($)<input type="number" min="0.01" max="10000" step="0.01" required="" name="meals_cents"/></label>',
        '<button type="submit">Submit report</button>',
        "</form>",
        "</section>",
        "<section>",
        '<h2>My reports <span class="connection connection-live">Live</span></h2>',
        '<div class="chips"><span class="chip">User-scoped</span><span class="chip">Service API · SSE</span></div>',
        "<p>Private report data, accessible only to its owner.</p>",
        '<ul class="cards">',
        '<li><strong class="total">$23.00</strong><span class="amounts">Travel $20.00 · Meals $3.00</span><time dateTime="2026-12-03T10:01:00Z">10:01:00 UTC</time></li>',
        '<li><strong class="total">$22.00</strong><span class="amounts">Travel $15.00 · Meals $7.00</span><time dateTime="2026-12-03T09:30:00Z">09:30:00 UTC</time></li>',
        "</ul>",
        "<details><summary>How it works</summary><p>The Reports API exposes an SSE feed for user-specific notifications. A ReportReady event signals that a report is available without exposing its financial data. The application retrieves the report through the API, which enforces ownership on every read.</p><p>This pattern allows applications and embedded UI plugins to consume private notifications while retaining application-level authorization over business data.</p></details>",
        "</section>",
        "<section>",
        '<h2>Tenant activity <span class="connection connection-live">Live</span></h2>',
        '<div class="chips"><span class="chip">Tenant-scoped</span><span class="chip">Direct Broker · SSE</span></div>',
        "<p>Shared activity without exposing private report data.</p>",
        '<p class="count"><span class="count-value">3</span><span class="count-label">Reports completed</span></p>',
        "<details><summary>How it works</summary><p>The initial count is retrieved from the Reports API. Subsequent updates arrive directly from the Event Broker. Platform authorization restricts event delivery to the authenticated user&#x27;s tenant, without exposing individual reports or expense amounts.</p><p>Once initialized, this section continues receiving updates independently of the Reports API.</p><p>The same consumption pattern can be used by independently developed UI plugins with appropriate broker-scoped credentials, without requiring an application-specific API integration.</p></details>",
        "</section>",
        "<section>",
        '<h2>Event stream <span class="connection connection-live">Live</span></h2>',
        '<div class="chips"><span class="chip">Tenant-scoped</span><span class="chip">Direct Broker · SSE</span></div>',
        "<p>Completion events delivered directly to the browser.</p>",
        '<ul class="events">',
        '<li><span class="event-type">ReportCompleted</span><code class="event-id">31000000-0000-4000-8000-000000000001</code><button type="button" class="copy-event-id">Copy</button><time dateTime="2026-12-03T10:00:00Z">10:00:00 UTC</time></li>',
        "</ul>",
        "<details><summary>How it works</summary><p>The browser acts as a native Event Broker consumer, with its own consumer group, event filter and locally persisted checkpoint.</p><p>On reconnection, consumption resumes from the last processed offset. If the checkpoint is no longer available, the consumer falls back to the earliest retained event.</p><p>No application API or application-specific service role is required for event consumption.</p></details>",
        "</section>",
        "</main>",
        '<footer><p>Powered by Gears · <a href="https://github.com/constructorfabric/gears-rust">Source code</a></p></footer>',
      ].join(""),
    );
    // The three How-it-works sections are collapsed by default: no `open`.
    expect(markup).not.toContain("<details open");
    expect((markup.match(/<details><summary>How it works<\/summary>/g) ?? []).length).toBe(3);
    for (const banned of BANNED) {
      expect(markup).not.toContain(banned);
    }
  });

  test("the user row names a known demo tenant and shows an unknown tenant id bare", () => {
    const base = {
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };
    const markupOf = (tenantId) =>
      renderToStaticMarkup(
        <App
          view={{ user: { name: "alice", tenantId }, ...base }}
          onSubmit={ignore}
          onSignOut={ignore}
        />,
      );

    expect(
      markupOf("a0000000-0000-4000-8000-000000000001"),
    ).toContain('<span class="user-tenant">Tenant A (a0000000-0000-4000-8000-000000000001)</span>');
    expect(
      markupOf("b0000000-0000-4000-8000-000000000002"),
    ).toContain('<span class="user-tenant">Tenant B (b0000000-0000-4000-8000-000000000002)</span>');
    // A claim the table does not know renders as the UUID alone, no label.
    expect(markupOf("1a2641d1-ff2e-72d6-92a1-51d2f5ec4628")).toContain(
      '<span class="user-tenant">1a2641d1-ff2e-72d6-92a1-51d2f5ec4628</span>',
    );
    // Each known tenant's row names only its own tenant. (The demo
    // walkthrough names both demo tenants in its text, on its own page; the
    // row is scoped.)
    expect(userRowOf(markupOf("a0000000-0000-4000-8000-000000000001"))).not.toContain("Tenant B");
    expect(userRowOf(markupOf("b0000000-0000-4000-8000-000000000002"))).not.toContain("Tenant A");
    // No claim, no tenant rendering at all.
    expect(markupOf(null)).not.toContain("user-tenant");
  });

  test("the tenant row shows the label with its full identifier", () => {
    const base = {
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };
    const markupOf = (tenantId) =>
      renderToStaticMarkup(
        <App
          view={{ user: { name: "alice", tenantId }, ...base }}
          onSubmit={ignore}
          onSignOut={ignore}
        />,
      );

    // A known tenant: the row shows the demo label with the claim's UUID in
    // parentheses, permanently visible, and carries no title attribute.
    const known = userRowOf(markupOf("b0000000-0000-4000-8000-000000000002"));
    expect(known).toContain(
      '<span class="user-tenant">Tenant B (b0000000-0000-4000-8000-000000000002)</span>',
    );
    expect(known).not.toContain("title=");
    // An unknown UUID: the bare UUID, no invented label or parentheses.
    expect(userRowOf(markupOf("1a2641d1-ff2e-72d6-92a1-51d2f5ec4628"))).toContain(
      '<span class="user-tenant">1a2641d1-ff2e-72d6-92a1-51d2f5ec4628</span>',
    );
  });

  test("the overview keeps one sentence of context, not three", () => {
    const view = {
      user: { name: "alice", tenantId: TENANT },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };

    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    // The dropped paragraph's content lives in the README; the page keeps
    // the heading block only.
    expect(markup).not.toContain("This example demonstrates asynchronous processing");
    expect(markup).toContain("<h1>Event Broker</h1>");
    expect(markup).toContain(
      '<p class="subtitle">Secure, event-driven applications with Gears.</p>',
    );
    expect(markup).toContain('<p class="example-label">Expense reports · Interactive example</p>');
  });

  test("the user row helper finds the row when a header block precedes it", () => {
    const view = {
      user: { name: "alice", tenantId: TENANT },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };

    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    const withHeader = '<div class="page-header"><span>header block</span></div>' + markup;
    const row = userRowOf(withHeader);
    expect(row).toContain('<div class="user-context">');
    expect(row).toContain('<span class="user-name">alice</span>');
    expect(row).toContain("Tenant A (a0000000-0000-4000-8000-000000000001)");
    expect(row).toContain('<button type="button">Sign out</button>');
  });

  test("a report row shows the total as the primary value with travel meals secondary and a compact timestamp", () => {
    const view = {
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: {
        cards: [
          {
            report_id: "21000000-0000-4000-8000-000000000009",
            travel_cents: 50000,
            meals_cents: 5000,
            total_cents: 55000,
            completed_at: "2026-12-03T07:59:19Z",
          },
        ],
      },
      activity: { count: null },
      completions: { completions: [] },
    };

    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    expect(markup).toContain('<strong class="total">$550.00</strong>');
    expect(markup).toContain('<span class="amounts">Travel $500.00 · Meals $50.00</span>');
    expect(markup).toContain('<time dateTime="2026-12-03T07:59:19Z">07:59:19 UTC</time>');
  });

  test("an event row shows the type label a monospace id and a copy action", () => {
    const view = {
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: {
        completions: [
          {
            event_id: "31000000-0000-4000-8000-000000000042",
            occurred_at: "2026-12-03T07:59:19Z",
          },
        ],
      },
    };

    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    expect(markup).toContain('<span class="event-type">ReportCompleted</span>');
    expect(markup).toContain('<code class="event-id">31000000-0000-4000-8000-000000000042</code>');
    expect(markup).toContain('<button type="button" class="copy-event-id">Copy</button>');
    expect(markup).toContain('<time dateTime="2026-12-03T07:59:19Z">07:59:19 UTC</time>');
  });

  test("a malformed timestamp renders no NaN time and keeps the raw value accessible", () => {
    const view = {
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: {
        completions: [
          {
            event_id: "31000000-0000-4000-8000-000000000007",
            occurred_at: "not-a-timestamp",
          },
        ],
      },
    };

    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    expect(markup).not.toContain("NaN");
    expect(markup).toContain('<time dateTime="not-a-timestamp"></time>');
  });

  test("the tenant activity and event stream cards show one shared indicator and my reports an independent one", () => {
    const view = {
      user: { name: "alice", tenantId: null },
      form: { notice: null },
      myReports: { cards: null, connection: "reconnecting" },
      activity: { count: null, connection: "live" },
      completions: { completions: [], connection: "live" },
    };

    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    // The two broker cards render the identical live indicator node; my
    // reports carries its own state.
    const live = '<span class="connection connection-live">Live</span>';
    expect(markup.split(live).length - 1).toBe(2);
    expect(markup).toContain(
      '<h2>My reports <span class="connection connection-reconnecting">Reconnecting</span></h2>',
    );
    expect(markup).not.toContain("connection-connecting");
    expect(markup).not.toContain("connection-unavailable");
  });

  test("a tenant claim of constructor renders the bare uuid not an inherited property", () => {
    const view = {
      user: { name: "alice", tenantId: "constructor" },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };

    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    expect(markup).toContain('<span class="user-tenant">constructor</span>');
    expect(markup).not.toContain("function");
    expect(markup).not.toContain("native code");
  });

  test("the architecture page shows the browser, broker and application processing layers", () => {
    const ArchitecturePage = pageRoot("#/architecture");
    const markup = renderToStaticMarkup(<ArchitecturePage />);
    const archAt = markup.indexOf('<section class="info-page architecture">');
    const footerAt = markup.indexOf("<footer>");
    expect(archAt).toBeGreaterThan(markup.indexOf('<header class="top-bar">'));
    expect(markup.indexOf("<h1>Architecture</h1>")).toBeGreaterThan(archAt);
    expect(markup.lastIndexOf("</section>")).toBeLessThan(footerAt);
    const arch = markup.slice(archAt, footerAt);
    const svg = arch.match(/<svg class="architecture-diagram"[\s\S]*?<\/svg>/)?.[0];
    expect(svg).toBeDefined();
    for (const label of [
      "Browser",
      "Submit report",
      "My reports",
      "Tenant activity &amp; Event stream",
      "Reports API",
      "Enforces scope on report reads",
      "Authorization resolver / PDP",
      "Gears Event Broker",
      "Retained event log · Policy enforcement · Consumer groups · Replay",
      "Application processing",
      "Consumer group per tenant",
      "Worker replicas",
      "Worker 1",
      "Worker 2",
      "One replica per partition at a time",
      "Requests go to the assigned replica",
      "One DB transaction",
      "Store report data",
      "Commit consumer offset",
      "Enqueue both outbox entries",
      "Worker SDK outbox publisher",
    ]) {
      expect(svg).toContain(`>${label}</text>`);
    }
    expect(svg.match(/>Gears Event Broker<\/text>/g)).toHaveLength(1);
    expect(svg.match(/>Authorization resolver \/ PDP<\/text>/g)).toHaveLength(1);
    expect(arch).not.toContain('<span class="chip">');
    expect(svg).toContain(
      'role="img" aria-labelledby="architecture-title" aria-describedby="architecture-description"',
    );
    expect(svg.match(/<desc id="architecture-description">([^<]+)<\/desc>/)?.[1]).toBe(
      "The browser submits report amounts with POST /reports/v1/reports. " +
      "The Reports API publishes ReportRequested. The broker retains the event log for replay from a retained sequence. " +
      "The broker requests policy evaluation from the Authorization resolver / PDP for publishing and consumer scope and enforces the decision. " +
      "The Reports API requests evaluation for get, list and count, then enforces the scope on its reads. " +
      "Application processing uses one consumer group per tenant shared by two replicas. A partition is assigned to one replica at a time, and each request goes to its partition’s assigned replica. " +
      "In one DB transaction the worker stores report data, commits the consumer offset and enqueues ReportReady and ReportCompleted. " +
      "After commit the worker wakes the SDK outbox publisher, which publishes the committed results to the broker. " +
      "The broker delivers ReportReady to the Reports API. My reports receives report_ready with the report ID on the private, owner-scoped SSE feed at /reports/v1/feed. " +
      "The browser requests GET /reports/v1/reports/{report_id} from the Reports API for authorized access to private report data. " +
      "The broker sends ReportCompleted directly to tenant members on /event-broker/v1/events:sse. The event carries no private report fields.",
    );
  });

  test("the desktop diagram labels each call, policy evaluation and delivery on its own connector", () => {
    const ArchitecturePage = pageRoot("#/architecture");
    const markup = renderToStaticMarkup(<ArchitecturePage />);
    expect(
      [...markup.matchAll(/<g class="architecture-edge ([^"]+)">([\s\S]*?)<\/g>/g)].map(([, edge, body]) => [
        edge,
        body.match(/class="architecture-line ([^"]+)"/)?.[1],
        [...body.matchAll(/<text [^>]+>([^<]+)<\/text>/g)].map(([, text]) => text),
      ]),
    ).toEqual([
      ["submission application-line", "application-line", ["Submit amounts"]],
      ["ready-notification private-line", "private-line", ["Private · owner-scoped SSE", "report_ready", "/reports/v1/feed", "Report ID only"]],
      ["retrieve-report application-line", "application-line", ["Authorized report read", "GET /reports/v1/reports/{report_id}", "Returns private report data"]],
      ["publish-request application-line", "application-line", ["Publish request", "ReportRequested"]],
      ["deliver-ready private-line", "private-line", ["Deliver to Reports API", "ReportReady"]],
      ["deliver-completed tenant-line", "tenant-line", ["Tenant-wide · direct SSE", "ReportCompleted", "/event-broker/v1/events:sse"]],
      ["evaluate-reads policy-line", "policy-line", ["Evaluate reads", "Get, list and count"]],
      ["evaluate-scope policy-line", "policy-line", ["Evaluate publish", "and consumer scope"]],
      ["consume-request application-line", "application-line", ["Route to assigned replica", "ReportRequested"]],
      ["write-results application-line", "application-line", ["Atomic commit"]],
      ["wake-outbox application-line", "application-line", ["Wake after commit"]],
      ["publish-results application-line", "application-line", ["Publish committed results", "ReportReady", "ReportCompleted"]],
    ]);
    expect(markup).toContain("POST /reports/v1/reports</text>");
  });

  test("the phone diagram presents the complete sequence and both deliveries in order", () => {
    const ArchitecturePage = pageRoot("#/architecture");
    const markup = renderToStaticMarkup(<ArchitecturePage />);
    const flow = markup.match(/<ol class="architecture-mobile"[^>]*>([\s\S]*?)<\/ol>/)?.[1];
    expect(flow).toBeDefined();
    const steps = [...flow.matchAll(/<li>([\s\S]*?)<\/li>/g)].map(([, step]) =>
      step.replace(/<\/(?:h2|h3|p)>/g, " ").replace(/<[^>]+>/g, "").trim(),
    );
    expect(steps).toEqual([
      "Submit report The browser sends the amounts with POST /reports/v1/reports.",
      "Reports API Publishes ReportRequested. For get, list and count it requests policy evaluation from the Authorization resolver / PDP and enforces the scope on its reads.",
      "Gears Event Broker Retained event log · Policy enforcement · Consumer groups · Replay Requests policy evaluation from the Authorization resolver / PDP for publishing and consumer scope, then enforces the decision. Replays events from a retained broker sequence.",
      "Application processing Two replicas share one consumer group per tenant. A partition is assigned to one replica at a time. The broker delivers each ReportRequested to its partition’s assigned replica.",
      "One DB transaction The worker stores report data, commits the consumer offset and enqueues ReportReady and ReportCompleted in the outbox.",
      "Worker SDK outbox publisher The worker wakes the publisher after commit. The publisher sends both committed results to the broker.",
      "Delivery Private · owner-scoped SSE The broker sends ReportReady to the Reports API. My reports receives report_ready with only the report ID on /reports/v1/feed. The browser sends GET /reports/v1/reports/{report_id} to the Reports API for authorized access to private report data. Tenant-wide · direct SSE The broker delivers ReportCompleted on /event-broker/v1/events:sse.",
    ]);
    expect(flow.match(/>Gears Event Broker<\/h2>/g)).toHaveLength(1);
  });

  test("the architecture page compares the two browser deliveries in one table", () => {
    const ArchitecturePage = pageRoot("#/architecture");
    const markup = renderToStaticMarkup(<ArchitecturePage />);
    const tables = markup.match(/<table[\s\S]*?<\/table>/g);
    expect(tables).toEqual([
      '<table class="architecture-comparison" aria-describedby="architecture-count-note">' +
      '<caption>Browser delivery paths</caption><thead><tr>' +
      '<th scope="col">Property</th><th scope="col">Application-mediated</th><th scope="col">Direct broker</th>' +
      '</tr></thead><tbody>' +
      '<tr><th scope="row">UI sections</th><td>My reports</td><td>Tenant activity, Event stream</td></tr>' +
      '<tr><th scope="row">Broker event</th><td><code>ReportReady</code></td><td><code>ReportCompleted</code></td></tr>' +
      '<tr><th scope="row">Visibility</th><td>Report owner</td><td>Tenant members</td></tr>' +
      '<tr><th scope="row">Transport</th><td>Reports API SSE</td><td>Event Broker SSE</td></tr>' +
      '<tr><th scope="row">Business data</th><td>Authorized REST retrieval</td><td>Not included in the event</td></tr>' +
      '<tr><th scope="row">Authorization enforcement</th><td>Broker and application</td><td>Broker</td></tr>' +
      '<tr><th scope="row">Application API dependency</th><td>Required</td><td>Live updates independent<sup>*</sup></td></tr>' +
      '</tbody></table>',
    ]);
    expect(markup).toContain(
      '<p id="architecture-count-note" class="architecture-caption">* The Reports API supplies the initial tenant count and refreshes it after a fallback replay catches up. Subsequent live event delivery goes directly from the broker to the browser.</p>',
    );
    expect(markup).toContain(
      '<p class="architecture-caption">Tenant activity and Event stream are two views of the same direct broker subscription. The Reports API feed also emits tenant-scoped <code>report_completed</code> metadata.</p>',
    );
    expect(markup.match(/two views of the same direct broker subscription/g)).toHaveLength(1);
  });

  test("the architecture diagram and connector legend use the same four styles", () => {
    const ArchitecturePage = pageRoot("#/architecture");
    const markup = renderToStaticMarkup(<ArchitecturePage />);
    const legend = markup.match(/<ul class="architecture-legend" aria-label="Connector legend">([\s\S]*?)<\/ul>/)?.[1];
    expect(legend).toBeDefined();
    expect(markup).toContain(
      '<p class="architecture-caption"><code>ReportRequested</code>, <code>ReportReady</code> and <code>ReportCompleted</code> are registered broker event types. The Reports API sends <code>report_ready</code> and <code>report_completed</code> as SSE frames.</p>',
    );
    expect(
      [...legend.matchAll(/<line class="architecture-line ([^"]+)"[^>]*><\/line><\/svg>([^<]+)<\/li>/g)].map(([, style, label]) => [style, label]),
    ).toEqual([
      ["application-line", "Application calls, processing and persistence"],
      ["private-line", "Private delivery"],
      ["tenant-line", "Direct tenant-wide delivery"],
      ["policy-line", "Policy evaluation"],
    ]);
  });

  // The publish command scenario 2 prints, byte-exact as it runs from
  // deploy/compose with the reports-api service stopped. The static renderer
  // escapes ' and " in text nodes.
  const escapeMarkup = (text) =>
    text.replaceAll("'", "&#x27;").replaceAll('"', "&quot;");
  const PUBLISH_COMMAND =
    'curl -sS -o /dev/null -w \'%{http_code}\\n\' -H "Authorization: Bearer $TOKEN" ' +
    "-H 'Content-Type: application/json' " +
    '-d \'{"id":"\'$ID\'",' +
    '"type":"gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~",' +
    '"subject_tenant":"a0000000-0000-4000-8000-000000000001",' +
    '"source":"expense-reports-demo","subject":"\'$ID\'",' +
    '"subject_type":"gts.fabrikam.finance.reports.report.v1~",' +
    '"subject_owner":"11000000-0000-4000-8000-000000000001",' +
    '"occurred_at":"\'$(date -u +%Y-%m-%dT%H:%M:%SZ)\'",' +
    '"data":{"travel_cents":3000,"meals_cents":500}}\' ' +
    "http://127.0.0.1:8080/event-broker/v1/events";

  test("the demo walkthrough page shows the three scenarios with the observation table and the verified commands", () => {
    const DemoWalkthroughPage = pageRoot("#/demo");
    const markup = renderToStaticMarkup(<DemoWalkthroughPage />);
    const walkAt = markup.indexOf('<section class="info-page demo-walkthrough">');
    // the section follows its own page heading and sits before the footer
    expect(markup.indexOf("<h1>Demo walkthrough</h1>")).toBeGreaterThan(walkAt);
    expect(walkAt).toBeLessThan(markup.indexOf("<footer>"));
    const walk = markup.slice(walkAt, markup.indexOf("</section>", walkAt));
    // the three scenario titles
    for (const title of [
      "User privacy and tenant isolation",
      "Independent event delivery",
      "Disconnect and resume",
    ]) {
      expect(walk).toContain(`<h3>${title}</h3>`);
    }
    // scenario 1's observation table, byte-exact
    expect(walk).toContain(
      "<thead><tr><th>User</th><th>Private report</th><th>Tenant activity</th><th>Completion event</th></tr></thead>",
    );
    expect(walk).toContain(
      "<tr><td>Alice</td><td>Visible</td><td>Updated</td><td>Received</td></tr>",
    );
    expect(walk).toContain(
      "<tr><td>Bob</td><td>Not visible</td><td>Updated</td><td>Received</td></tr>",
    );
    expect(walk).toContain(
      "<tr><td>Cara</td><td>Not visible</td><td>Unchanged</td><td>Not received</td></tr>",
    );
    // the supporting explanation, verbatim
    expect(walk).toContain(
      "The application protects private business data, while the platform controls event delivery according to the authenticated identity and authorization policy.",
    );
    // scenario 2: the verified commands and the Compose service names
    expect(walk).toContain("docker compose stop reports-api");
    expect(walk).toContain("docker compose start reports-api");
    expect(walk).toContain(escapeMarkup(PUBLISH_COMMAND));
    expect(walk).toContain(escapeMarkup("sed -n 's/^ALICE_PASSWORD=//p' .env | tr -d '\\n'"));
    expect(walk).toContain("client_id=reports-cli");
    expect(walk).toContain("jq -r .access_token");
    for (const service of ["reports-api", "event-broker", "reports-worker", "haproxy", "postgres"]) {
      expect(walk).toContain(service);
    }
    // scenario 3: the checkpoint storage keys and the first-time-vs-resume
    // difference
    expect(walk).toContain("expense-reports.feed.");
    expect(walk).toContain("expense-reports.broker-feed.");
    expect(walk).toContain("seeks the stored offset");
    expect(walk).toContain("seeks <code>latest</code>");
  });

  test("each walkthrough scenario follows the fixed structure", () => {
    const DemoWalkthroughPage = pageRoot("#/demo");
    const markup = renderToStaticMarkup(<DemoWalkthroughPage />);
    const walkAt = markup.indexOf('<section class="info-page demo-walkthrough">');
    const walk = markup.slice(walkAt, markup.indexOf("</section>", walkAt));
    // Three scenarios, in the spec's order, each under one class scheme.
    const starts = [];
    let at = 0;
    while ((at = walk.indexOf('<div class="scenario">', at)) !== -1) {
      starts.push(at);
      at += 1;
    }
    expect(starts.length).toBe(3);
    for (const [index, start] of starts.entries()) {
      const scenario = walk.slice(
        start,
        index + 1 < starts.length ? starts[index + 1] : walk.length,
      );
      // The title opens the scenario; the elements follow in the fixed order.
      // Scenario 1 needs no prerequisites block; scenarios 2 and 3 do.
      const classes =
        index === 0
          ? ["scenario-objective", "scenario-steps", "scenario-observations", "scenario-what"]
          : [
              "scenario-objective",
              "scenario-prerequisites",
              "scenario-steps",
              "scenario-observations",
              "scenario-what",
            ];
      expect(scenario.indexOf("<h3>")).toBeGreaterThan(-1);
      expect(scenario.indexOf("<h3>")).toBeLessThan(scenario.indexOf('class="scenario-objective"'));
      let previous = -1;
      for (const cls of classes) {
        const at = scenario.indexOf(`class="${cls}"`);
        expect(at, `scenario ${index + 1} carries ${cls}`).toBeGreaterThan(-1);
        expect(at, `scenario ${index + 1} orders ${cls}`).toBeGreaterThan(previous);
        previous = at;
      }
      expect(scenario).toContain('<ol class="scenario-steps">');
    }
  });

  test("the walkthrough titles the three scenarios the spec names", () => {
    const DemoWalkthroughPage = pageRoot("#/demo");
    const markup = renderToStaticMarkup(<DemoWalkthroughPage />);
    const walkAt = markup.indexOf('<section class="info-page demo-walkthrough">');
    const walk = markup.slice(walkAt, markup.indexOf("</section>", walkAt));
    // Exactly three scenario headings, one per spec title.
    expect((walk.match(/<h3>/g) ?? []).length).toBe(3);
    for (const title of [
      "User privacy and tenant isolation",
      "Independent event delivery",
      "Disconnect and resume",
    ]) {
      expect((walk.match(new RegExp(`<h3>${title}</h3>`, "g")) ?? []).length).toBe(1);
    }
  });

  test("a command block copies its command to the clipboard", () => {
    const writeText = vi.fn(() => Promise.resolve());
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    try {
      const DemoWalkthroughPage = pageRoot("#/demo");
      const page = DemoWalkthroughPage();
      const blocks = [];
      // The walk executes the page's components (safe under the useState
      // stand-in) and gathers the command blocks it renders.
      const collect = (node) => {
        if (Array.isArray(node)) {
          for (const child of node) {
            collect(child);
          }
          return;
        }
        if (!node || typeof node !== "object" || !node.props) {
          return;
        }
        if (typeof node.type === "function") {
          collect(node.type(node.props));
          return;
        }
        if (node.props.className === "command-block") {
          blocks.push(node);
          return;
        }
        collect(node.props.children);
      };
      collect(page);
      // Scenario 2's publish and restore blocks and scenario 3's republish.
      expect(blocks.length).toBe(3);
      const [pre, button] = [].concat(blocks[0].props.children);
      const command = pre.props.children.props.children;
      // The clicked affordance is the publish block's: the copied text is the
      // block's own, token acquisition and POST endpoint included.
      expect(typeof command).toBe("string");
      expect(command).toContain("grant_type=password");
      expect(command).toContain("http://127.0.0.1:8080/event-broker/v1/events");
      expect(button.props.className).toBe("command-copy");
      button.props.onClick();
      expect(writeText).toHaveBeenCalledTimes(1);
      expect(writeText).toHaveBeenCalledWith(command);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  test("the form takes dollars and an amount with more than two decimals is refused with the notice and submits nothing", () => {
    expect(formSubmission("1.2", "1")).toStrictEqual({
      accepted: true,
      travelCents: 120,
      mealsCents: 100,
    });
    expect(formSubmission("10", "0.01")).toStrictEqual({
      accepted: true,
      travelCents: 1000,
      mealsCents: 1,
    });
    expect(formSubmission("1.205", "1")).toStrictEqual({
      accepted: false,
      notice: "Enter amounts with at most two decimals ($1.20)",
    });
    expect(formSubmission("1", "1.005")).toStrictEqual({
      accepted: false,
      notice: "Enter amounts with at most two decimals ($1.20)",
    });
  });

  test("the operational page renders the four sections and links the two info pages", () => {
    const view = {
      user: { name: "alice", tenantId: TENANT },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };

    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    // the four primary sections, by their headings
    for (const heading of [
      "<h2>Submit an expense report</h2>",
      "<h2>My reports ",
      "<h2>Tenant activity ",
      "<h2>Event stream ",
    ]) {
      expect(markup).toContain(heading);
    }
    // the informative sections live on their own pages: neither heading nor
    // collapsible appears on the operational page
    expect(markup).not.toContain("<h1>Architecture</h1>");
    expect(markup).not.toContain("<h1>Demo walkthrough</h1>");
    expect(markup).not.toContain("<summary>Architecture</summary>");
    expect(markup).not.toContain("<summary>Demo walkthrough</summary>");
    // the persistent navigation links the two info pages
    expect(markup).toContain('<a href="#/architecture" class="page-nav-item">Architecture</a>');
    expect(markup).toContain('<a href="#/demo" class="page-nav-item">Demo walkthrough</a>');
  });

  test("the navigation row sits between the header and the main container", () => {
    const view = {
      user: { name: "alice", tenantId: TENANT },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };

    const markup = renderToStaticMarkup(
      <App view={view} route={activeRoute("#/")} onSubmit={ignore} onSignOut={ignore} />,
    );
    // the nav row opens directly at the header's close and closes directly
    // at the main container's opening
    const headerEnd = markup.indexOf("</header>") + "</header>".length;
    const navStart = markup.indexOf('<nav class="page-nav"');
    const navEnd = markup.indexOf("</nav>") + "</nav>".length;
    expect(navStart).toBe(headerEnd);
    expect(markup.indexOf("<main>")).toBe(navEnd);
    // both info pages are reachable from the row
    expect(markup).toContain('<a href="#/architecture" class="page-nav-item">Architecture</a>');
    expect(markup).toContain('<a href="#/demo" class="page-nav-item">Demo walkthrough</a>');
  });

  test("the navigation highlights only the active page", () => {
    const view = {
      user: { name: "alice", tenantId: TENANT },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };

    const markupOfHash = (hash) =>
      renderToStaticMarkup(
        <App view={view} route={activeRoute(hash)} onSubmit={ignore} onSignOut={ignore} />,
      );

    // The three items of the row, in row order: the base markup every item
    // carries, and the active variant only the route's own item carries.
    const item = (href, label, active) =>
      active
        ? `<a href="${href}" class="page-nav-item page-nav-active" aria-current="page">${label}</a>`
        : `<a href="${href}" class="page-nav-item">${label}</a>`;
    const navRow = (activeHref) =>
      `<nav class="page-nav" aria-label="Pages">` +
      item("#/", "Overview", activeHref === "#/") +
      item("#/architecture", "Architecture", activeHref === "#/architecture") +
      item("#/demo", "Demo walkthrough", activeHref === "#/demo") +
      `</nav>`;

    for (const hash of ["#/", "#/architecture", "#/demo"]) {
      expect(markupOfHash(hash)).toContain(navRow(hash));
    }
  });

  test("every page renders the same header, navigation and footer", () => {
    const view = {
      user: { name: "alice", tenantId: TENANT },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };

    const operational = renderToStaticMarkup(
      <App view={view} route={activeRoute("#/")} onSubmit={ignore} onSignOut={ignore} />,
    );
    const ArchitecturePage = pageRoot("#/architecture");
    const architecture = renderToStaticMarkup(<ArchitecturePage />);
    const DemoWalkthroughPage = pageRoot("#/demo");
    const demo = renderToStaticMarkup(<DemoWalkthroughPage />);

    // the shared header, with the three-segment platform breadcrumb, and
    // the shared footer
    const header =
      '<header class="top-bar"><span class="platform-label">Gears / Examples / Event Broker</span></header>';
    const footer =
      '<footer><p>Powered by Gears · <a href="https://github.com/constructorfabric/gears-rust">Source code</a></p></footer>';
    for (const markup of [operational, architecture, demo]) {
      expect(markup.startsWith(header)).toBe(true);
      expect(markup.endsWith(footer)).toBe(true);
      // the persistent navigation makes the Back link redundant
      expect(markup).not.toContain(">Back</a>");
    }

    // the nav row on every page, with that page's own item active
    const rowOf = (markup) =>
      markup.slice(markup.indexOf('<nav class="page-nav"'), markup.indexOf("</nav>") + "</nav>".length);
    expect(rowOf(operational)).toContain(
      '<a href="#/" class="page-nav-item page-nav-active" aria-current="page">Overview</a>',
    );
    expect(rowOf(architecture)).toContain(
      '<a href="#/architecture" class="page-nav-item page-nav-active" aria-current="page">Architecture</a>',
    );
    expect(rowOf(demo)).toContain(
      '<a href="#/demo" class="page-nav-item page-nav-active" aria-current="page">Demo walkthrough</a>',
    );
  });

  test("the demo page is titled Demo walkthrough", () => {
    const DemoWalkthroughPage = pageRoot("#/demo");
    const demoMarkup = renderToStaticMarkup(<DemoWalkthroughPage />);
    expect(demoMarkup).toContain("<h1>Demo walkthrough</h1>");

    const view = {
      user: { name: "alice", tenantId: TENANT },
      form: { notice: null },
      myReports: { cards: null },
      activity: { count: null },
      completions: { completions: [] },
    };
    const markup = renderToStaticMarkup(
      <App view={view} onSubmit={ignore} onSignOut={ignore} />,
    );
    // the old label survives nowhere on the operational page, in a heading
    // or in a collapsible summary
    expect(markup).not.toContain("Try the demo");
    expect(markup).not.toContain("<summary>Try the demo</summary>");
  });

  test("the architecture route renders the architecture page", () => {
    const ArchitecturePage = pageRoot("#/architecture");
    expect(renderToStaticMarkup(<ArchitecturePage />)).toBe(ARCHITECTURE_PAGE_MARKUP);
  });

  test("the demo route renders the demo walkthrough page", () => {
    const DemoWalkthroughPage = pageRoot("#/demo");
    expect(renderToStaticMarkup(<DemoWalkthroughPage />)).toBe(DEMO_WALKTHROUGH_PAGE_MARKUP);
  });

  test("an unknown hash renders the operational page", () => {
    expect(pageRoot("#/anything-else")).toBe(App);
    expect(pageRoot("")).toBe(App);
    expect(pageRoot("#/")).toBe(App);
  });
});
