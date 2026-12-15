#!/usr/bin/env bash
# The manual demo: starts the example, waits until every service is ready and
# prints a guide for a person who clicks through the page. It checks nothing
# after the start.
#
#   ./demo/manual.sh               starts the example, then prints the guide
#   ./demo/manual.sh --print-only  prints the guide only; reads no file and
#                                  starts nothing
#
# Exit 0 once the guide is printed, 2 for a wrong argument. When the example
# does not become ready, the exit is run.sh's and no guide is printed.
set -uo pipefail

# The guide's paths are relative to the repository root, where the reader runs
# its commands. demo/manual.expected.txt is a copy the e2e suite compares with.
guide() {
  cat <<'TEXT'
The expense-reports example is running.
Page:   http://127.0.0.1:8080
Users:  alice, bob (tenant A); cara (tenant B). Passwords: examples/event-broker-expense-reports/deploy/compose/.env (ALICE_PASSWORD, BOB_PASSWORD, CARA_PASSWORD)
Sign-in: https://localhost:8443 uses a local CA. Import examples/event-broker-expense-reports/deploy/compose/.certs/ca.pem into your browser, or accept the warning once.
Logs:   docker compose -f examples/event-broker-expense-reports/deploy/compose/compose.yaml logs -f reports-worker-1 reports-worker-2 reports-api

Step 1 - definitions (P5)
  Open examples/event-broker-expense-reports/reports/reports-sdk/src/contract.rs.
  In the end you shall see one topic and three event types; Ready carries only report_id, Completed carries nothing.

Step 2 - sign in
  Open a private window, go to http://127.0.0.1:8080 and sign in on the Keycloak page as alice.
  Open a second private window (or another browser) and sign in as bob: one browser profile holds one sign-in.
  In the end you shall see each user's name at the top, "No reports yet" under My reports and "0" beside "Reports completed" under Tenant activity in both windows.

Step 3 - a private report (P3, P8, P2)
  In Alice's window enter travel $20.00 and meals $15.00, press Submit report.
  In the end you shall see a card "$35.00" with "Travel $20.00 · Meals $15.00" in Alice's window only, and in the logs
  "report request received" then "report ready committed" for Alice.

Step 4 - tenant-wide activity (P1)
  Look at both windows.
  In the end you shall see "1" beside "Reports completed" under Tenant activity in Alice's and Bob's windows; Bob has no card.

Step 5 - another tenant (P4)
  Sign in as cara in a third private window or browser. Submit travel $9.00, meals $1.00.
  In the end you shall see Cara's card "$10.00" and "1" beside "Reports completed" in her window, while Alice and Bob still show "1" beside "Reports completed".

Step 6 - two workers share the work (P6)
  In Alice's window submit three more reports.
  In the end you shall see "report ready committed" lines from both reports-worker-1 and reports-worker-2 in the logs
  (submit one or two more if one worker has not shown a line yet).

Step 7 - stop and resume a worker (P7)
  Run: docker compose -f examples/event-broker-expense-reports/deploy/compose/compose.yaml stop reports-worker-2
  Submit one report in Bob's window, then run: docker compose -f examples/event-broker-expense-reports/deploy/compose/compose.yaml start reports-worker-2
  In the end you shall see "worker joined its group" from reports-worker-1 with all 8 partitions, Bob's card, then "resuming partition from the stored offset"
  from reports-worker-2, and no card twice in any window.

Stop the example: docker compose -f examples/event-broker-expense-reports/deploy/compose/compose.yaml down -v
TEXT
}

case "$#:${1:-}" in
  "0:") ;;
  "1:--print-only")
    guide
    exit 0
    ;;
  *)
    echo "usage: ./demo/manual.sh [--print-only]" >&2
    exit 2
    ;;
esac

EX=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

# run.sh's own output goes to standard error, so standard output carries the
# guide alone.
"$EX/run.sh" -d --wait --wait-timeout 180 >&2
status=$?
if ((status != 0)); then
  echo "manual demo: the example did not become ready (run.sh exit $status); read next:" \
    "docker compose -f $EX/compose.yaml ps, then docker compose -f $EX/compose.yaml logs" >&2
  exit "$status"
fi
guide
