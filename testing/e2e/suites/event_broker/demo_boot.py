#!/usr/bin/env python3
"""Boot the event-broker e2e topology and hold it for a manual eventctl walkthrough.

Not a test: pytest does not collect this file (pytest.ini's `python_files` is
`test_*.py`) and it defines no test functions; run it by hand.

Run from the repo root, after the binaries exist (`make e2e-event-broker-build`
builds the two below plus eventctl):

    E2E_BINARY=$PWD/target/eb-e2e/cf-gears-event-broker-server \
    E2E_FLIGHT_CONTROL_BINARY=$PWD/target/debug/test-flight-control \
    .venv/bin/python testing/e2e/suites/event_broker/demo_boot.py

Prints the EVENTCTL_* exports to paste into a second terminal; Ctrl-C (SIGINT)
or SIGTERM stops the stack. Unix only: the run parks in `signal.pause()`. Uses
the e2e suite's own topology and config patching, so the booted environment is
exactly the one the suite's rows run on (memory backend, the committed
standalone config, the demo topic and event types admitted).
"""
import os
import signal
import sys
import tempfile
import uuid
from pathlib import Path

REPO = Path.cwd()
if not (REPO / "testing/e2e/suites/event_broker/topology.py").is_file():
    raise SystemExit("run this script from the repo root")

sys.path.insert(0, str(REPO / "testing" / "e2e"))
sys.path.insert(0, str(REPO / "testing" / "e2e" / "suites"))

# The helper reuses the suite's config patch and demo entities so the booted
# stack is the suite's own; if those move, this import moves with them.
from event_broker import conftest as suite  # noqa: E402

root = Path(tempfile.mkdtemp(prefix="eventctl-demo-"))
namespace = f"evbk_demo_{uuid.uuid4().hex[:8]}"
pair = suite.FlightControlBrokerEnv(
    root,
    broker_config=lambda text, home, sidecars: suite._patch_config(
        text, home, sidecars, namespace
    ),
    documents=suite._EXTRA_ENTITIES,
)

with suite.own_sidecars(suite.backend_sidecars(), redact=pair.redact) as sidecars:
    pair.sidecars = sidecars
    with pair:
        print("the stack is up; paste these into the terminal you drive eventctl from:", flush=True)
        print(f'export EVENTCTL_BROKER="{pair.base_url}"', flush=True)
        print(f'export EVENTCTL_REGISTRY="{pair.flight_control_base_url}"', flush=True)
        print(f'export EVENTCTL_TOKEN="{suite.OWNER_TOKEN}"', flush=True)
        print(f'export EVENTCTL_IDENTITY_SUBJECT="{suite.OWNER_SUBJECT}"', flush=True)
        print(f'export EVENTCTL_IDENTITY_TENANT="{suite.OWNER_TENANT}"', flush=True)
        print(f'export EVENTCTL="{REPO / "target/debug/eventctl"}"', flush=True)
        print("Ctrl-C here stops the broker and flight control.", flush=True)
        # A background launch inherits SIGINT ignored (a non-interactive shell
        # sets it SIG_IGN for `&` children and CPython keeps that); register
        # the handler so both Ctrl-C and `kill -INT` stop the stack.
        signal.signal(signal.SIGINT, signal.default_int_handler)
        signal.signal(signal.SIGTERM, signal.default_int_handler)
        signal.pause()
