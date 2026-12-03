import hashlib
import json
import shutil
import stat
import traceback
from pathlib import Path

import pytest
import yaml

import perf
from fakes import FakeClock, FakeCommands, FakeHttp
from runner import stack
from runner.env import CommandResult, HttpResponse, StackEnv, real_env
from runner.secrets import PROCESS_SECRET_ENV, read_run_secret
from runner.stack import (
    Entities,
    StackError,
    bring_up,
    build_images,
    expected_entities,
    image_tag,
)
from runner.tokens import TokenError

SUITE = Path(__file__).resolve().parents[1]
REPO_ROOT = Path(__file__).resolve().parents[4]
VALIDATION = SUITE / "profiles" / "validation.yaml"
GOLDEN = SUITE / "tests" / "golden" / "validation"
RUN_ID = "00000000-0000-4000-8000-000000000001"
PROJECT = "eb-perf-00000000-0000-4000-8000-000000000001"
FLIGHT_CONTROL_IMAGE = "eb-perf/flight-control:test"
POLICY_IMAGE = "eb-perf/perf-pdp:test"
IMAGE = "eb-perf/event-broker:test"
BASE = "http://127.0.0.1:49153"
TOPICS_URL = f"{BASE}/event-broker/v1/topics"
EVENT_TYPES_URL = f"{BASE}/event-broker/v1/event-types"
# What an entity listing sends: the broker's largest page and the minted worker bearer.
# The expected call lists spell the same values inline.
LISTING_PARAMS = {"limit": "200"}
LISTING_HEADERS = {"Authorization": "Bearer test-worker-token"}
EVENTS_URL = f"{BASE}/event-broker/v1/events"
TOPICS = [
    "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
    "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
    "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
    "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
]
EVENT_TYPES = [
    "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
    "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~",
    "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
    "gts.cf.core.events.event.v1~cf.perf.t0002.empty.v1~",
    "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
    "gts.cf.core.events.event.v1~cf.perf.t0003.empty.v1~",
    "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
    "gts.cf.core.events.event.v1~cf.perf.t0004.empty.v1~",
]
PROBE_IDS = {
    TOPICS[0]: "4ff7c3f7-5760-53d5-8e46-e961d6055635",
    TOPICS[1]: "89f1bcb0-7778-54cf-9e5f-ad5055d0b64f",
    TOPICS[2]: "eb55f754-e891-5505-917b-60fca3a264c5",
    TOPICS[3]: "3042e7b9-c40b-5c69-b810-78551051beec",
}
PRODUCER_NOT_FOUND = HttpResponse(
    404,
    b'{"status": 404, "context": {"resource_type": "gts.cf.core.events.producer.v1~", '
    b'"resource_name": "4b7ff16b-7ec5-5c2a-bef3-6c87d67b3d99"}}',
)
NOT_PROVISIONED = HttpResponse(503, b'{"status": 503, "detail": "not provisioned yet"}')
OK = CommandResult(0, "", "")
SHA = "0123456789ab"
PORT = CommandResult(0, "127.0.0.1:49153\n", "")
KEYCLOAK_REALM_URL = "https://127.0.0.1:8443/realms/eb-perf"
FC_BASE = "http://127.0.0.1:49154"
POLICY_BASE = "http://127.0.0.1:49155"
PORT_FC = CommandResult(0, "127.0.0.1:49154\n", "")
PORT_POLICY = CommandResult(0, "127.0.0.1:49155\n", "")
DIFF_HEAD = ["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--binary", "HEAD"]


# Plumbing: the run dir, the compose prefix, and request/response builders.


@pytest.fixture(autouse=True)
def worker_token(monkeypatch) -> None:
    monkeypatch.setattr(stack, "mint_worker_token", lambda run_dir: "test-worker-token")


@pytest.fixture
def run_dir(tmp_path: Path) -> Path:
    run = tmp_path / "run"
    run.mkdir()
    for name in ("compose.yaml", "eb-standalone-1.yaml", "profile.resolved.yaml"):
        shutil.copy(GOLDEN / name, run / name)
    shutil.copy(SUITE / "config" / "flight-control.yaml", run / "flight-control.yaml")
    return run


def compose(run: Path, *args: str) -> list[str]:
    return [
        "docker",
        "compose",
        "--project-name",
        PROJECT,
        "--file",
        str(run / "compose.yaml"),
        *args,
    ]


def port(run: Path, service: str, private_port: str, index: int = 1) -> list[str]:
    return compose(run, "port", "--index", str(index), service, private_port)


def certs(run: Path) -> list[str]:
    return [str(perf.CERTS_SCRIPT), str(run / "keycloak" / "certs")]


def with_policy_replicas(run: Path, replicas: int) -> None:
    """Gives `run` the compose file of a profile whose policy has `replicas` replicas."""
    document = yaml.safe_load((run / "compose.yaml").read_text())
    document["services"]["policy"]["deploy"] = {"replicas": replicas}
    (run / "compose.yaml").write_text(yaml.safe_dump(document, sort_keys=False))


def inspect(image: str = IMAGE) -> list[str]:
    return ["docker", "image", "inspect", "--format", "{{.Id}}", image]


def exited(run: Path) -> list[str]:
    return compose(run, "ps", "--all", "--status", "exited", "--services")


def page(ids: list[str], next_cursor: str) -> HttpResponse:
    return page_body(
        {"items": [{"id": i} for i in ids], "page_info": {"limit": 200, "next_cursor": next_cursor}}
    )


def last_page(ids: list[str]) -> HttpResponse:
    return page_body(
        {"items": [{"id": i} for i in ids], "page_info": {"limit": 200, "next_cursor": None}}
    )


def page_body(body: object) -> HttpResponse:
    return HttpResponse(200, json.dumps(body).encode())


def probe(topic: str, event_type: str) -> tuple[str, str, dict, dict]:
    return (
        "POST",
        EVENTS_URL,
        {
            "id": PROBE_IDS[topic],
            "type": event_type,
            "subject_tenant": "00000000-0000-0000-0000-00000000000a",
            "source": "eb-perf-probe",
            "subject": "probe",
            "subject_type": "gts.cf.perf.identity.worker.v1~",
            "occurred_at": "2000-01-01T00:00:00Z",
            "data": {},
            "meta": {
                "version": 1,
                "producer": "4b7ff16b-7ec5-5c2a-bef3-6c87d67b3d99",
                "previous": 0,
                "sequence": 1,
            },
        },
        {"Authorization": "Bearer test-worker-token"},
    )


def git(repo: Path, *args: str) -> list[str]:
    return ["git", "-C", str(repo), *args]


def stack_env(commands: FakeCommands, http: FakeHttp, clock: FakeClock) -> StackEnv:
    return StackEnv(commands=commands, http=http, clock=clock)


def started(run: Path) -> list[tuple[list[str], CommandResult | int]]:
    return [
        (inspect(FLIGHT_CONTROL_IMAGE), OK),
        (inspect(POLICY_IMAGE), OK),
        (inspect(IMAGE), OK),
        (compose(run, "up", "--detach", "--no-build"), 0),
        (port(run, "flight-control", "8087"), PORT_FC),
        (port(run, "policy", "8082"), PORT_POLICY),
        (port(run, "eb-standalone-1", "8081"), PORT),
    ]


def ready_and_listed(run: Path) -> list:
    return [
        (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run)), HttpResponse(200, b"")),
        (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
        (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
        (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
        (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(TOPICS)),
        (("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(EVENT_TYPES)),
    ]


def ca_pem(run: Path) -> Path:
    return run / "keycloak" / "certs" / "ca.pem"


def registry(run: Path) -> list[str]:
    return compose(run, "logs", "--no-color", "eb-standalone-1")


def test_a_clean_tree_tags_the_image_with_the_short_head_sha(tmp_path):
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (git(tmp_path, *DIFF_HEAD), OK),
            (git(tmp_path, "ls-files", "--others", "--exclude-standard", "-z"), OK),
        ]
    )

    tag = image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    assert tag == "0123456789ab"
    commands.assert_done()


def test_a_dirty_tree_appends_a_hash_of_the_diff_and_the_untracked_files(tmp_path):
    (tmp_path / "b.txt").write_bytes(b"second\n")
    (tmp_path / "a.txt").write_bytes(b"first\n")
    diff = "diff --git a/x.rs b/x.rs\n-old\n+new\n"
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (
                git(tmp_path, *DIFF_HEAD),
                CommandResult(0, diff, ""),
            ),
            (
                git(tmp_path, "ls-files", "--others", "--exclude-standard", "-z"),
                CommandResult(0, "b.txt\0a.txt\0", ""),
            ),
        ]
    )

    tag = image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    digest = hashlib.sha256(
        b"diff --git a/x.rs b/x.rs\n-old\n+new\n"
        + b"a.txt\0first\n\0"
        + b"b.txt\0second\n\0"
    ).hexdigest()
    assert tag == f"0123456789ab-{digest[:12]}"
    commands.assert_done()


def test_an_untracked_file_alone_makes_the_tree_dirty(tmp_path):
    (tmp_path / "new.txt").write_bytes(b"content\n")
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (git(tmp_path, *DIFF_HEAD), OK),
            (
                git(tmp_path, "ls-files", "--others", "--exclude-standard", "-z"),
                CommandResult(0, "new.txt\0", ""),
            ),
        ]
    )

    tag = image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    digest = hashlib.sha256(b"new.txt\0content\n\0").hexdigest()
    assert tag == f"0123456789ab-{digest[:12]}"
    commands.assert_done()


def test_a_failed_git_command_raises_with_its_stderr(tmp_path):
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (
                git(tmp_path, *DIFF_HEAD),
                CommandResult(128, "", "fatal: bad revision 'HEAD'\n"),
            ),
        ]
    )

    with pytest.raises(StackError) as error:
        image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    assert str(error.value) == "git diff failed: fatal: bad revision 'HEAD'"
    commands.assert_done()


def test_a_tracked_diff_alone_makes_the_tree_dirty(tmp_path):
    diff = "diff --git a/x.rs b/x.rs\n-old\n+new\n"
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (
                git(tmp_path, *DIFF_HEAD),
                CommandResult(0, diff, ""),
            ),
            (git(tmp_path, "ls-files", "--others", "--exclude-standard", "-z"), OK),
        ]
    )

    tag = image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    digest = hashlib.sha256(b"diff --git a/x.rs b/x.rs\n-old\n+new\n").hexdigest()
    assert tag == f"0123456789ab-{digest[:12]}"
    commands.assert_done()


def test_a_diff_that_is_not_utf8_hashes_its_raw_bytes(tmp_path):
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (
                git(tmp_path, *DIFF_HEAD),
                CommandResult(0, "a\udcffb", ""),
            ),
            (git(tmp_path, "ls-files", "--others", "--exclude-standard", "-z"), OK),
        ]
    )

    tag = image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    digest = hashlib.sha256(b"a\xffb").hexdigest()
    assert tag == f"0123456789ab-{digest[:12]}"
    commands.assert_done()


def test_an_untracked_symlink_to_a_directory_hashes_its_link_target(tmp_path):
    (tmp_path / "sub").mkdir()
    (tmp_path / "link").symlink_to("sub")
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (
                git(tmp_path, *DIFF_HEAD),
                CommandResult(0, "d\n", ""),
            ),
            (
                git(tmp_path, "ls-files", "--others", "--exclude-standard", "-z"),
                CommandResult(0, "link\0", ""),
            ),
        ]
    )

    tag = image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    digest = hashlib.sha256(b"d\n" + b"link\0" + b"symlink:sub\0").hexdigest()
    assert tag == f"0123456789ab-{digest[:12]}"
    commands.assert_done()


def test_an_untracked_nested_repo_counts_as_a_marker(tmp_path):
    (tmp_path / "inner").mkdir()
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (git(tmp_path, *DIFF_HEAD), OK),
            (
                git(tmp_path, "ls-files", "--others", "--exclude-standard", "-z"),
                CommandResult(0, "inner/\0", ""),
            ),
        ]
    )

    tag = image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    digest = hashlib.sha256(b"" + b"inner/\0nested-repo\0").hexdigest()
    assert tag == f"0123456789ab-{digest[:12]}"
    commands.assert_done()


def test_an_untracked_path_that_vanished_is_reported(tmp_path):
    commands = FakeCommands(
        [
            (git(tmp_path, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (git(tmp_path, *DIFF_HEAD), OK),
            (
                git(tmp_path, "ls-files", "--others", "--exclude-standard", "-z"),
                CommandResult(0, "gone.txt\0", ""),
            ),
        ]
    )

    with pytest.raises(StackError) as error:
        image_tag(tmp_path, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    assert str(error.value) == (
        f"cannot read untracked file gone.txt: "
        f"[Errno 2] No such file or directory: '{tmp_path}/gone.txt'"
    )
    commands.assert_done()


def test_build_skips_images_that_already_exist(run_dir):
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), CommandResult(0, "sha256:abc\n", "")),
            (inspect(POLICY_IMAGE), CommandResult(0, "sha256:abc\n", "")),
            (inspect(IMAGE), CommandResult(0, "sha256:abc\n", "")),
        ]
    )

    built = build_images(run_dir, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    assert built == []
    assert commands.calls == [inspect(FLIGHT_CONTROL_IMAGE), inspect(POLICY_IMAGE), inspect(IMAGE)]
    commands.assert_done()


def test_build_runs_compose_build_when_an_image_is_missing(run_dir):
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), CommandResult(0, "sha256:abc\n", "")),
            (inspect(POLICY_IMAGE), CommandResult(0, "sha256:abc\n", "")),
            (inspect(IMAGE), CommandResult(1, "", "Error: No such image\n")),
            (compose(run_dir, "build"), 0),
        ]
    )

    built = build_images(run_dir, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    assert built == ["eb-perf/event-broker:test"]
    commands.assert_done()


def test_a_failed_compose_build_raises_with_its_exit_code(run_dir):
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), CommandResult(1, "", "Error: No such image\n")),
            (inspect(POLICY_IMAGE), CommandResult(0, "sha256:abc\n", "")),
            (inspect(IMAGE), CommandResult(0, "sha256:abc\n", "")),
            (compose(run_dir, "build"), 17),
        ]
    )

    with pytest.raises(StackError) as error:
        build_images(run_dir, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    assert str(error.value) == "docker compose build failed with exit code 17"
    commands.assert_done()


def test_the_build_command_tags_a_clean_tree_with_the_head_sha(tmp_path, capsys):
    out = tmp_path / "run"
    flight_control_image = "eb-perf/flight-control:0123456789ab"
    policy_image = "eb-perf/perf-pdp:0123456789ab"
    image = "eb-perf/event-broker:0123456789ab"
    loadgen_image = "eb-perf/loadgen:0123456789ab"
    commands = FakeCommands(
        [
            (git(REPO_ROOT, "rev-parse", "--short=12", "HEAD"), CommandResult(0, f"{SHA}\n", "")),
            (git(REPO_ROOT, *DIFF_HEAD), OK),
            (git(REPO_ROOT, "ls-files", "--others", "--exclude-standard", "-z"), OK),
            (["docker", "image", "inspect", "--format", "{{.Id}}", flight_control_image], OK),
            (["docker", "image", "inspect", "--format", "{{.Id}}", policy_image], OK),
            (["docker", "image", "inspect", "--format", "{{.Id}}", image], OK),
            (["docker", "image", "inspect", "--format", "{{.Id}}", loadgen_image], OK),
        ]
    )
    argv = ["build", str(VALIDATION), "--run-id", RUN_ID, "--out", str(out)]

    code = perf.main(argv, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == "images up to date: 0123456789ab\n"
    assert captured.err == ""
    compose_file = yaml.safe_load((out / "compose.yaml").read_text())
    assert compose_file["services"]["eb-standalone-1"]["image"] == image
    commands.assert_done()


def test_the_build_command_prints_each_image_it_built(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), CommandResult(1, "", "Error: No such image\n")),
            (inspect(POLICY_IMAGE), CommandResult(1, "", "Error: No such image\n")),
            (inspect(IMAGE), CommandResult(1, "", "Error: No such image\n")),
            (compose(out, "build"), 0),
            (["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/loadgen:test"], OK),
        ]
    )
    argv = ["build", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == (
        "image eb-perf/flight-control:test built\n"
        "image eb-perf/perf-pdp:test built\n"
        "image eb-perf/event-broker:test built\n"
    )
    assert captured.err == ""
    commands.assert_done()


def test_up_refuses_an_image_that_is_not_built_before_writing_anything(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), CommandResult(0, "sha256:abc\n", "")),
            (inspect(POLICY_IMAGE), CommandResult(0, "sha256:abc\n", "")),
            (inspect(IMAGE), CommandResult(1, "", "Error: No such image\n")),
        ]
    )
    http = FakeHttp([])
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == ""
    assert captured.err == (
        "stack failed: image eb-perf/event-broker:test is not built; run perf.py build first\n"
    )
    assert not out.exists()
    assert commands.calls == [inspect(FLIGHT_CONTROL_IMAGE), inspect(POLICY_IMAGE), inspect(IMAGE)]
    assert http.calls == []
    commands.assert_done()


def test_an_image_inspect_failure_other_than_a_missing_image_is_reported(tmp_path, capsys):
    out = tmp_path / "run"
    daemon_down = (
        "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. "
        "Is the docker daemon running?\n"
    )
    commands = FakeCommands([(inspect(FLIGHT_CONTROL_IMAGE), CommandResult(1, "", daemon_down))])
    http = FakeHttp([])
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == ""
    assert captured.err == (
        "stack failed: docker image inspect eb-perf/flight-control:test failed with exit code 1: "
        "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. "
        "Is the docker daemon running?\n"
    )
    assert not out.exists()
    assert commands.calls == [inspect(FLIGHT_CONTROL_IMAGE)]
    assert http.calls == []
    commands.assert_done()


def test_up_waits_for_readyz_then_entities_then_provisioning(run_dir):
    nothing_exited = (exited(run_dir), OK)
    commands = FakeCommands(
        started(run_dir)
        + [nothing_exited] * 3
        + [(registry(run_dir), OK)]
        + [nothing_exited]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), ConnectionRefusedError(111, "Connection refused")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(503, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(TOPICS[:3])),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), page(TOPICS[:2], "c2")),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "c2"}, LISTING_HEADERS, None),
                last_page(TOPICS[2:]),
            ),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
            (probe(TOPICS[0], EVENT_TYPES[0]), NOT_PROVISIONED),
            (probe(TOPICS[0], EVENT_TYPES[0]), PRODUCER_NOT_FOUND),
            (probe(TOPICS[1], EVENT_TYPES[2]), PRODUCER_NOT_FOUND),
            (probe(TOPICS[2], EVENT_TYPES[4]), PRODUCER_NOT_FOUND),
            (probe(TOPICS[3], EVENT_TYPES[6]), PRODUCER_NOT_FOUND),
        ]
    )
    clock = FakeClock(100.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/topics",
            {"limit": "200", "cursor": "c2"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "logs", "--no-color", "eb-standalone-1"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
    ]
    assert clock.sleeps == [0.5, 0.5, 0.5, 0.5]
    stack_text = (run_dir / "stack.json").read_text()
    assert json.loads(stack_text) == {
        "project": "eb-perf-00000000-0000-4000-8000-000000000001",
        "run_id": "00000000-0000-4000-8000-000000000001",
        "endpoints": {"eb-standalone-1": "http://127.0.0.1:49153"},
    }
    assert stack_text == json.dumps(json.loads(stack_text), indent=2) + "\n"
    readiness_text = (run_dir / "readiness.json").read_text()
    assert json.loads(readiness_text) == {
        "readyz_seconds": 1.0,
        "keycloak_seconds": 0.0,
        "flight_control_seconds": 0.0,
        "policy_seconds": 0.0,
        "entities_seconds": 0.5,
        "provisioned_seconds": 0.5,
        "topics": [
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
        ],
        "event_types": [
            "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0002.empty.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0003.empty.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0004.empty.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ],
    }
    assert readiness_text == json.dumps(json.loads(readiness_text), indent=2) + "\n"
    commands.assert_done()
    http.assert_done()


def test_the_provisioning_probe_body_matches_the_publish_request_dto(run_dir):
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    posts = [call for call in http.calls if call[0] == "POST"]
    assert len(posts) == 4
    assert posts[0] == (
        "POST",
        EVENTS_URL,
        {
            "id": "4ff7c3f7-5760-53d5-8e46-e961d6055635",
            "type": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
            "subject_tenant": "00000000-0000-0000-0000-00000000000a",
            "source": "eb-perf-probe",
            "subject": "probe",
            "subject_type": "gts.cf.perf.identity.worker.v1~",
            "occurred_at": "2000-01-01T00:00:00Z",
            "data": {},
            "meta": {
                "version": 1,
                "producer": "4b7ff16b-7ec5-5c2a-bef3-6c87d67b3d99",
                "previous": 0,
                "sequence": 1,
            },
        },
        {"Authorization": "Bearer test-worker-token"},
    )
    commands.assert_done()
    http.assert_done()


def test_the_entity_listing_sends_the_minted_worker_token_as_a_bearer(run_dir):
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(TOPICS)),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
        ]
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/topics",
            {"limit": "200"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/event-types",
            {"limit": "200"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    commands.assert_done()
    http.assert_done()


def test_the_entity_wait_follows_next_cursor_until_null(run_dir):
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), page(TOPICS[:1], "k=1/2")),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "k=1/2"}, LISTING_HEADERS, None),
                page(TOPICS[1:3], "k=3/4"),
            ),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "k=3/4"}, LISTING_HEADERS, None),
                last_page(TOPICS[3:]),
            ),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                page(EVENT_TYPES[:4], "e=1/2"),
            ),
            (
                ("GET", EVENT_TYPES_URL, {"limit": "200", "cursor": "e=1/2"},
                 LISTING_HEADERS, None),
                last_page(EVENT_TYPES[4:]),
            ),
        ]
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/topics",
            {"limit": "200", "cursor": "k=1/2"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/topics",
            {"limit": "200", "cursor": "k=3/4"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/event-types",
            {"limit": "200", "cursor": "e=1/2"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert clock.sleeps == []
    commands.assert_done()
    http.assert_done()


def test_a_repeated_next_cursor_ends_the_listing(run_dir):
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), page(TOPICS[:2], "c1")),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "c1"}, LISTING_HEADERS, None),
                page(TOPICS[2:], "c1"),
            ),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
        ]
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/topics",
            {"limit": "200", "cursor": "c1"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert clock.sleeps == []
    commands.assert_done()
    http.assert_done()


def test_the_listing_stops_after_the_page_limit(run_dir, monkeypatch):
    monkeypatch.setattr(stack, "_MAX_PAGES", 3)
    commands = FakeCommands(
        started(run_dir) + [(exited(run_dir), OK), (registry(run_dir), OK)]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), page(TOPICS[:1], "c1")),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "c1"}, LISTING_HEADERS, None),
                page(TOPICS[1:2], "c2"),
            ),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "c2"}, LISTING_HEADERS, None),
                page(TOPICS[2:3], "c3"),
            ),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), page(TOPICS[:2], "c1")),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "c1"}, LISTING_HEADERS, None),
                last_page(TOPICS[2:]),
            ),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
        ]
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    # The second poll follows `c1` again: the followed cursors are per listing.
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/topics",
            {"limit": "200", "cursor": "c1"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/topics",
            {"limit": "200", "cursor": "c2"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        (
            "GET",
            "http://127.0.0.1:49153/event-broker/v1/topics",
            {"limit": "200", "cursor": "c1"},
            {"Authorization": "Bearer test-worker-token"},
            None,
        ),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "logs", "--no-color", "eb-standalone-1"),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


def test_a_failed_compose_up_raises_with_its_exit_code(run_dir):
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 1),
        ]
    )

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    assert str(error.value) == "docker compose up failed with exit code 1"
    commands.assert_done()


def test_a_port_answer_that_is_not_a_loopback_port_is_refused(run_dir):
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
            (port(run_dir, "flight-control", "8087"), PORT_FC),
            (port(run_dir, "policy", "8082"), PORT_POLICY),
            (
                port(run_dir, "eb-standalone-1", "8081"),
                CommandResult(0, "0.0.0.0:49153\n", ""),
            ),
        ]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
        ]
    )

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, FakeClock(0.0)))

    assert str(error.value) == (
        "docker compose port --index 1 eb-standalone-1 8081 answered '0.0.0.0:49153'"
    )
    commands.assert_done()


def test_a_failed_port_command_reports_its_stderr(run_dir):
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
            (port(run_dir, "flight-control", "8087"), PORT_FC),
            (port(run_dir, "policy", "8082"), PORT_POLICY),
            (
                port(run_dir, "eb-standalone-1", "8081"),
                CommandResult(1, "", "no container found for eb-standalone-1\n"),
            ),
        ]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
        ]
    )

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, FakeClock(0.0)))

    assert str(error.value) == (
        "docker compose port --index 1 eb-standalone-1 8081 failed with exit code 1: "
        "no container found for eb-standalone-1"
    )
    commands.assert_done()


def test_a_list_page_that_is_not_200_fails_the_entity_poll(run_dir):
    commands = FakeCommands(
        started(run_dir) + [(exited(run_dir), OK), (registry(run_dir), OK)]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), page(TOPICS[:2], "c2")),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "c2"}, LISTING_HEADERS, None),
                HttpResponse(503, b""),
            ),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
        ]
        + ready_and_listed(run_dir)[4:]
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert clock.sleeps == [0.5]
    assert json.loads((run_dir / "readiness.json").read_text())["entities_seconds"] == 0.5
    commands.assert_done()
    http.assert_done()


def listed_after_one_failed_topics_page(
    run: Path, failed_page: HttpResponse | BaseException
) -> list:
    return [
        (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run)), HttpResponse(200, b"")),
        (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
        (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
        (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
        (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), failed_page),
        (("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(EVENT_TYPES)),
        (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(TOPICS)),
        (("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(EVENT_TYPES)),
    ] + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]


def test_a_connection_failure_during_the_entity_wait_is_a_failed_poll(run_dir):
    failed_page = OSError("connection refused")
    commands = FakeCommands(
        started(run_dir) + [(exited(run_dir), OK), (registry(run_dir), OK)]
    )
    http = FakeHttp(listed_after_one_failed_topics_page(run_dir, failed_page))
    clock = FakeClock(0.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "logs", "--no-color", "eb-standalone-1"),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


def test_a_list_page_that_is_not_json_is_a_failed_poll(run_dir):
    failed_page = HttpResponse(200, b"<html>")
    commands = FakeCommands(
        started(run_dir) + [(exited(run_dir), OK), (registry(run_dir), OK)]
    )
    http = FakeHttp(listed_after_one_failed_topics_page(run_dir, failed_page))
    clock = FakeClock(0.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "logs", "--no-color", "eb-standalone-1"),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


def test_a_list_page_without_items_is_a_failed_poll(run_dir):
    failed_page = HttpResponse(200, b"{}")
    commands = FakeCommands(
        started(run_dir) + [(exited(run_dir), OK), (registry(run_dir), OK)]
    )
    http = FakeHttp(listed_after_one_failed_topics_page(run_dir, failed_page))
    clock = FakeClock(0.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "logs", "--no-color", "eb-standalone-1"),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


# Each page would list every topic, or raise, if its shape were not checked.
@pytest.mark.parametrize(
    "body",
    [
        [{"id": t} for t in TOPICS],
        {"items": 5, "page_info": {"limit": 200, "next_cursor": None}},
        {"items": [{"id": t} for t in TOPICS] + [1], "page_info": {"next_cursor": None}},
        {"items": [{"id": t} for t in TOPICS] + [{}], "page_info": {"next_cursor": None}},
        {"items": [{"id": t} for t in TOPICS] + [{"id": 1}], "page_info": {"next_cursor": None}},
        {"items": [{"id": t} for t in TOPICS], "page_info": None},
        {"items": [{"id": t} for t in TOPICS], "page_info": {"limit": 200}},
        {"items": [{"id": t} for t in TOPICS], "page_info": {"next_cursor": 1}},
    ],
    ids=[
        "page-not-an-object",
        "items-not-a-list",
        "item-not-an-object",
        "item-without-id",
        "id-not-a-string",
        "page-info-not-an-object",
        "next-cursor-missing",
        "next-cursor-not-a-string",
    ],
)
def test_a_list_page_that_breaks_the_documented_shape_is_a_failed_poll(run_dir, body):
    failed_page = page_body(body)
    commands = FakeCommands(
        started(run_dir) + [(exited(run_dir), OK), (registry(run_dir), OK)]
    )
    http = FakeHttp(listed_after_one_failed_topics_page(run_dir, failed_page))
    clock = FakeClock(0.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "logs", "--no-color", "eb-standalone-1"),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


def failed_up_script(run: Path) -> list[tuple[list[str], CommandResult | int]]:
    return [
        (inspect(FLIGHT_CONTROL_IMAGE), OK),
        (inspect(POLICY_IMAGE), OK),
        (inspect(IMAGE), OK),
        (certs(run), OK),
        (inspect(FLIGHT_CONTROL_IMAGE), OK),
        (inspect(POLICY_IMAGE), OK),
        (inspect(IMAGE), OK),
        (compose(run, "up", "--detach", "--no-build"), 0),
        (exited(run), CommandResult(0, "eb-standalone-1\n", "")),
        (
            compose(run, "logs", "--no-color", "--timestamps", "postgres"),
            CommandResult(0, "postgres log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "keycloak"),
            CommandResult(0, "keycloak log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "flight-control"),
            CommandResult(0, "flight-control log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "policy"),
            CommandResult(0, "policy log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
            CommandResult(0, "broker log\n", ""),
        ),
    ]


def test_up_fails_fast_when_a_container_exits_during_startup(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        failed_up_script(out)
        + [(compose(out, "down", "--volumes", "--remove-orphans"), OK)]
    )
    http = FakeHttp(
        [
            (
                ("GET", KEYCLOAK_REALM_URL, None, ca_pem(out)),
                ConnectionRefusedError(111, "Connection refused"),
            )
        ]
    )
    clock = FakeClock(0.0)
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, clock))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == ""
    assert captured.err == (
        f"stack failed: eb-standalone-1 exited during startup; "
        f"its log is {out}/logs/eb-standalone-1.log\n"
    )
    assert (out / "logs" / "postgres.log").read_text() == "postgres log\n"
    assert (out / "logs" / "keycloak.log").read_text() == "keycloak log\n"
    assert (out / "logs" / "flight-control.log").read_text() == "flight-control log\n"
    assert (out / "logs" / "policy.log").read_text() == "policy log\n"
    assert (out / "logs" / "eb-standalone-1.log").read_text() == "broker log\n"
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        compose(out, "ps", "--all", "--status", "exited", "--services"),
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    assert clock.sleeps == []
    assert not (out / "stack.json").exists()
    commands.assert_done()
    http.assert_done()


def test_up_generates_the_certs_before_it_starts_the_stack(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (certs(out), OK),
        ]
        + started(out)
        + [(registry(out), OK)]
    )
    http = FakeHttp(
        ready_and_listed(out)
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (0, f"{out}\n", "")
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        port(out, "flight-control", "8087"),
        port(out, "policy", "8082"),
        port(out, "eb-standalone-1", "8081"),
        compose(out, "logs", "--no-color", "eb-standalone-1"),
    ]
    commands.assert_done()
    http.assert_done()


def test_up_with_a_failing_certs_script_starts_nothing(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (certs(out), CommandResult(3, "", "openssl: no entropy\n")),
        ]
    )
    http = FakeHttp([])
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: keycloak/certs.sh failed with exit code 3: openssl: no entropy\n",
    )
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
    ]
    assert not (out / "logs").exists()
    commands.assert_done()
    http.assert_done()


def test_up_with_keep_saves_logs_and_leaves_a_failed_stack_running(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(failed_up_script(out))
    http = FakeHttp(
        [
            (
                ("GET", KEYCLOAK_REALM_URL, None, ca_pem(out)),
                ConnectionRefusedError(111, "Connection refused"),
            )
        ]
    )
    argv = [
        "up",
        str(VALIDATION),
        "--run-id",
        RUN_ID,
        "--image-tag",
        "test",
        "--out",
        str(out),
        "--keep",
    ]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.err == (
        f"stack failed: eb-standalone-1 exited during startup; "
        f"its log is {out}/logs/eb-standalone-1.log\n"
    )
    assert (out / "logs" / "postgres.log").read_text() == "postgres log\n"
    assert (out / "logs" / "keycloak.log").read_text() == "keycloak log\n"
    assert (out / "logs" / "flight-control.log").read_text() == "flight-control log\n"
    assert (out / "logs" / "policy.log").read_text() == "policy log\n"
    assert (out / "logs" / "eb-standalone-1.log").read_text() == "broker log\n"
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        compose(out, "ps", "--all", "--status", "exited", "--services"),
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
    ]
    commands.assert_done()
    http.assert_done()


def interrupted_up_script(run: Path) -> list[tuple[list[str], CommandResult | int]]:
    return [
        (inspect(FLIGHT_CONTROL_IMAGE), OK),
        (inspect(POLICY_IMAGE), OK),
        (inspect(IMAGE), OK),
        (certs(run), OK),
        (inspect(FLIGHT_CONTROL_IMAGE), OK),
        (inspect(POLICY_IMAGE), OK),
        (inspect(IMAGE), OK),
        (compose(run, "up", "--detach", "--no-build"), 0),
        (port(run, "flight-control", "8087"), PORT_FC),
        (port(run, "policy", "8082"), PORT_POLICY),
        (port(run, "eb-standalone-1", "8081"), PORT),
        (
            compose(run, "logs", "--no-color", "--timestamps", "postgres"),
            CommandResult(0, "postgres log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "keycloak"),
            CommandResult(0, "keycloak log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "flight-control"),
            CommandResult(0, "flight-control log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "policy"),
            CommandResult(0, "policy log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
            CommandResult(0, "broker log\n", ""),
        ),
    ]


def interrupted_at_keycloak_script(run: Path) -> list[tuple[list[str], CommandResult | int]]:
    return [
        (inspect(FLIGHT_CONTROL_IMAGE), OK),
        (inspect(POLICY_IMAGE), OK),
        (inspect(IMAGE), OK),
        (certs(run), OK),
        (inspect(FLIGHT_CONTROL_IMAGE), OK),
        (inspect(POLICY_IMAGE), OK),
        (inspect(IMAGE), OK),
        (compose(run, "up", "--detach", "--no-build"), 0),
        (
            compose(run, "logs", "--no-color", "--timestamps", "postgres"),
            CommandResult(0, "postgres log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "keycloak"),
            CommandResult(0, "keycloak log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "flight-control"),
            CommandResult(0, "flight-control log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "policy"),
            CommandResult(0, "policy log\n", ""),
        ),
        (
            compose(run, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
            CommandResult(0, "broker log\n", ""),
        ),
    ]


def test_up_tears_down_after_an_unexpected_error(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        interrupted_up_script(out)
        + [(compose(out, "down", "--volumes", "--remove-orphans"), OK)]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(out)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), RuntimeError("boom")),
        ]
    )
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == ""
    assert captured.err == "stack failed: unexpected RuntimeError: boom\n"
    assert (out / "logs" / "postgres.log").read_text() == "postgres log\n"
    assert (out / "logs" / "keycloak.log").read_text() == "keycloak log\n"
    assert (out / "logs" / "flight-control.log").read_text() == "flight-control log\n"
    assert (out / "logs" / "policy.log").read_text() == "policy log\n"
    assert (out / "logs" / "eb-standalone-1.log").read_text() == "broker log\n"
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        port(out, "flight-control", "8087"),
        port(out, "policy", "8082"),
        port(out, "eb-standalone-1", "8081"),
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    commands.assert_done()
    http.assert_done()


def test_up_with_keep_leaves_the_stack_running_after_an_unexpected_error(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(interrupted_up_script(out))
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(out)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), RuntimeError("boom")),
        ]
    )
    argv = [
        "up",
        str(VALIDATION),
        "--run-id",
        RUN_ID,
        "--image-tag",
        "test",
        "--out",
        str(out),
        "--keep",
    ]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == ""
    assert captured.err == "stack failed: unexpected RuntimeError: boom\n"
    assert (out / "logs" / "postgres.log").read_text() == "postgres log\n"
    assert (out / "logs" / "keycloak.log").read_text() == "keycloak log\n"
    assert (out / "logs" / "flight-control.log").read_text() == "flight-control log\n"
    assert (out / "logs" / "policy.log").read_text() == "policy log\n"
    assert (out / "logs" / "eb-standalone-1.log").read_text() == "broker log\n"
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        port(out, "flight-control", "8087"),
        port(out, "policy", "8082"),
        port(out, "eb-standalone-1", "8081"),
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
    ]
    commands.assert_done()
    http.assert_done()


def test_up_tears_down_when_interrupted(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        interrupted_at_keycloak_script(out)
        + [(compose(out, "down", "--volumes", "--remove-orphans"), OK)]
    )
    http = FakeHttp([(("GET", KEYCLOAK_REALM_URL, None, ca_pem(out)), KeyboardInterrupt())])
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 130
    assert captured.out == ""
    assert captured.err == "stack failed: interrupted\n"
    assert (out / "logs" / "postgres.log").read_text() == "postgres log\n"
    assert (out / "logs" / "keycloak.log").read_text() == "keycloak log\n"
    assert (out / "logs" / "flight-control.log").read_text() == "flight-control log\n"
    assert (out / "logs" / "policy.log").read_text() == "policy log\n"
    assert (out / "logs" / "eb-standalone-1.log").read_text() == "broker log\n"
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    commands.assert_done()
    http.assert_done()


def test_up_still_tears_down_when_saving_logs_fails(tmp_path, capsys):
    out = tmp_path / "run"
    out.mkdir()
    (out / "logs").write_text("")
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (certs(out), OK),
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(out, "up", "--detach", "--no-build"), 0),
            (exited(out), CommandResult(0, "eb-standalone-1\n", "")),
            (compose(out, "down", "--volumes", "--remove-orphans"), OK),
        ]
    )
    http = FakeHttp(
        [
            (
                ("GET", KEYCLOAK_REALM_URL, None, ca_pem(out)),
                ConnectionRefusedError(111, "Connection refused"),
            )
        ]
    )
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == ""
    assert captured.err == (
        f"stack failed: eb-standalone-1 exited during startup; "
        f"its log is {out}/logs/eb-standalone-1.log\n"
        f"stack failed: saving logs failed: FileExistsError: [Errno 17] File exists: "
        f"'{out}/logs'\n"
    )
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        compose(out, "ps", "--all", "--status", "exited", "--services"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    commands.assert_done()
    http.assert_done()


def test_up_still_tears_down_when_saving_logs_is_interrupted(tmp_path, capsys, monkeypatch):
    def interrupted(run: Path, env: StackEnv) -> None:
        raise KeyboardInterrupt

    monkeypatch.setattr(perf, "save_logs", interrupted)
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (certs(out), OK),
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(out, "up", "--detach", "--no-build"), 0),
            (exited(out), CommandResult(0, "eb-standalone-1\n", "")),
            (compose(out, "down", "--volumes", "--remove-orphans"), OK),
        ]
    )
    http = FakeHttp(
        [
            (
                ("GET", KEYCLOAK_REALM_URL, None, ca_pem(out)),
                ConnectionRefusedError(111, "Connection refused"),
            )
        ]
    )
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    with pytest.raises(KeyboardInterrupt):
        perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    captured = capsys.readouterr()
    assert captured.out == ""
    assert captured.err == (
        f"stack failed: eb-standalone-1 exited during startup; "
        f"its log is {out}/logs/eb-standalone-1.log\n"
    )
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        compose(out, "ps", "--all", "--status", "exited", "--services"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    commands.assert_done()
    http.assert_done()


def test_readyz_that_never_answers_200_times_out(run_dir):
    # 360 sleeps of 0.5s: the poll at 179.5s still sleeps, the poll at 180s refuses.
    polls = 361
    commands = FakeCommands(started(run_dir) + [(exited(run_dir), OK)] * polls)
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
        ]
        + [(("GET", f"{BASE}/readyz", None), HttpResponse(503, b""))] * polls
    )
    clock = FakeClock(1000.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == "eb-standalone-1 not ready within 180s (GET /readyz)"
    assert clock.sleeps == [0.5] * 360
    assert clock.now == 1180.0
    assert not (run_dir / "stack.json").exists()
    commands.assert_done()
    http.assert_done()


def test_a_topic_missing_from_the_list_times_out_naming_it(run_dir):
    # The poll at 60s is at the deadline: it asks for nothing and keeps the last answers.
    polls = 121
    commands = FakeCommands(started(run_dir) + [(exited(run_dir), OK)] * polls)
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
        ]
        + [
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(TOPICS[:3])),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
        ]
        * (polls - 1)
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "entities not listed within 60s: topics missing "
        "[gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1], event types missing []"
    )
    assert clock.sleeps == [0.5] * 120
    commands.assert_done()
    http.assert_done()


def test_an_event_type_missing_from_the_list_times_out_naming_it(run_dir):
    # The poll at 60s is at the deadline: it asks for nothing and keeps the last answers.
    polls = 121
    commands = FakeCommands(started(run_dir) + [(exited(run_dir), OK)] * polls)
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
        ]
        + [
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(TOPICS)),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES[:7]),
            ),
        ]
        * (polls - 1)
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "entities not listed within 60s: topics missing [], event types missing "
        "[gts.cf.core.events.event.v1~cf.perf.t0004.empty.v1~]"
    )
    assert clock.sleeps == [0.5] * 120
    commands.assert_done()
    http.assert_done()


class SlowListings(FakeHttp):
    """Each listing page takes 2 seconds of `clock`; every other request takes none."""

    def __init__(self, script: list, clock: FakeClock):
        super().__init__(script)
        self._clock = clock

    def get_query(self, url, params, headers=None, *, ca_pem=None):
        self._clock.now += 2.0
        return super().get_query(url, params, headers, ca_pem=ca_pem)


def topic_page(number: int, answer: HttpResponse) -> tuple[tuple, HttpResponse]:
    """The request for the topic listing's page `number`, from 1, and its answer."""
    cursor = {} if number == 1 else {"cursor": f"c{number}"}
    return (("GET", TOPICS_URL, {"limit": "200", **cursor}, LISTING_HEADERS, None), answer)


def test_a_slow_listing_stops_at_the_entity_deadline(run_dir):
    # 30 pages of 2 seconds: the last one is asked for at 58s and answers at the 60s deadline.
    pages = [topic_page(n, page(TOPICS[:3], f"c{n + 1}")) for n in range(1, 31)]
    commands = FakeCommands(started(run_dir) + [(exited(run_dir), OK)])
    clock = FakeClock(0.0)
    http = SlowListings(ready_and_listed(run_dir)[:4] + pages, clock)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "entities not listed within 60s: topics missing "
        "[gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1], event types missing "
        "[gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0002.empty.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0003.empty.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0004.empty.v1~]"
    )
    assert http.calls[4:] == [request for request, _ in pages]
    assert clock.now == 60.0
    assert clock.sleeps == []
    assert not (run_dir / "stack.json").exists()
    commands.assert_done()
    http.assert_done()


def test_a_poll_whose_last_answer_arrives_at_the_deadline_still_counts(run_dir):
    # The topics end at 58s, so the event types are asked for before the deadline.
    pages = [topic_page(n, page([], f"c{n + 1}")) for n in range(1, 29)]
    pages.append(topic_page(29, last_page(TOPICS)))
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    clock = FakeClock(0.0)
    http = SlowListings(
        ready_and_listed(run_dir)[:4]
        + pages
        + ready_and_listed(run_dir)[5:]
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)],
        clock,
    )

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert json.loads((run_dir / "readiness.json").read_text())["entities_seconds"] == 60.0
    assert clock.sleeps == []
    commands.assert_done()
    http.assert_done()


def test_the_last_answers_stand_for_a_listing_the_deadline_left_out(run_dir):
    # The first poll lists every event type and ends at 4s; the second one's topics end at 60.5s,
    # so its event types are never asked for.
    pages = [topic_page(n, page([], f"c{n + 1}")) for n in range(1, 28)]
    pages.append(topic_page(28, last_page(TOPICS)))
    commands = FakeCommands(started(run_dir) + [(exited(run_dir), OK), (registry(run_dir), OK)])
    clock = FakeClock(0.0)
    http = SlowListings(
        ready_and_listed(run_dir)[:4]
        + [topic_page(1, last_page(TOPICS[:3]))]
        + ready_and_listed(run_dir)[5:]
        + pages
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)],
        clock,
    )

    bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    readiness = json.loads((run_dir / "readiness.json").read_text())
    assert readiness["entities_seconds"] == 60.5
    assert readiness["topics"] == sorted(TOPICS)
    assert readiness["event_types"] == sorted(EVENT_TYPES)
    commands.assert_done()
    http.assert_done()


def test_each_entity_poll_and_each_provisioning_probe_carries_its_own_token(run_dir, monkeypatch):
    minted = []

    def mint(run: Path) -> str:
        minted.append(run)
        return f"token-{len(minted)}"

    monkeypatch.setattr(stack, "mint_worker_token", mint)

    def listed_with(token: str, topics: list[str]) -> list:
        bearer = {"Authorization": f"Bearer {token}"}
        return [
            (("GET", TOPICS_URL, {"limit": "200"}, bearer, None), last_page(topics)),
            (("GET", EVENT_TYPES_URL, {"limit": "200"}, bearer, None), last_page(EVENT_TYPES)),
        ]

    def probed_with(token: str, topic: int, answer: HttpResponse | BaseException) -> tuple:
        method, url, body, _ = probe(TOPICS[topic], EVENT_TYPES[2 * topic])
        return ((method, url, body, {"Authorization": f"Bearer {token}"}), answer)

    commands = FakeCommands(
        started(run_dir)
        + [(exited(run_dir), OK), (registry(run_dir), OK)]
        + [(exited(run_dir), OK)] * 2
    )
    http = FakeHttp(
        ready_and_listed(run_dir)[:4]
        + listed_with("token-1", TOPICS[:3])
        + listed_with("token-2", TOPICS)
        + [
            probed_with("token-3", 0, NOT_PROVISIONED),
            probed_with("token-4", 0, OSError("connection refused")),
            probed_with("token-5", 0, PRODUCER_NOT_FOUND),
            probed_with("token-6", 1, PRODUCER_NOT_FOUND),
            probed_with("token-7", 2, PRODUCER_NOT_FOUND),
            probed_with("token-8", 3, PRODUCER_NOT_FOUND),
        ]
    )

    bring_up(run_dir, RUN_ID, stack_env(commands, http, FakeClock(0.0)))

    assert minted == [run_dir] * 8
    commands.assert_done()
    http.assert_done()


def script_mints(monkeypatch, answers: list[str | BaseException]) -> list:
    """Mints `answers` in order, raising the exceptions; returns those not minted yet."""
    left = list(answers)

    def mint(run: Path) -> str:
        assert left, "unscripted mint"
        answer = left.pop(0)
        if isinstance(answer, BaseException):
            raise answer
        return answer

    monkeypatch.setattr(stack, "mint_worker_token", mint)
    return left


def provisioned_probes() -> list:
    return [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]


def test_a_mint_that_cannot_connect_is_a_failed_entity_poll(run_dir, monkeypatch):
    token = "test-worker-token"
    mints = script_mints(monkeypatch, [token, TimeoutError("timed out")] + [token] * 5)
    commands = FakeCommands(
        started(run_dir) + [(exited(run_dir), OK)] * 2 + [(registry(run_dir), OK)]
    )
    http = FakeHttp(
        ready_and_listed(run_dir)[:4]
        + [topic_page(1, last_page(TOPICS[:3]))]
        + ready_and_listed(run_dir)[5:]
        + ready_and_listed(run_dir)[4:]
        + provisioned_probes()
    )
    clock = FakeClock(0.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert clock.sleeps == [0.5] * 2
    assert mints == []
    commands.assert_done()
    http.assert_done()


def test_a_mint_that_never_connects_times_out_naming_the_entities_and_the_mint(
    run_dir, monkeypatch
):
    # The poll at 60s is at the deadline: it mints nothing.
    refused = ConnectionRefusedError(111, "Connection refused")
    mints = script_mints(monkeypatch, [refused] * 120)
    commands = FakeCommands(started(run_dir) + [(exited(run_dir), OK)] * 121)
    http = FakeHttp(ready_and_listed(run_dir)[:4])
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "entities not listed within 60s: topics missing "
        "[gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1, "
        "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1, "
        "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1, "
        "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1], event types missing "
        "[gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0002.empty.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0003.empty.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~, "
        "gts.cf.core.events.event.v1~cf.perf.t0004.empty.v1~]; "
        "the last token mint failed: [Errno 111] Connection refused"
    )
    assert clock.sleeps == [0.5] * 120
    assert mints == []
    commands.assert_done()
    http.assert_done()


@pytest.mark.parametrize(
    ("refused_first", "mint_note"),
    [(False, "; the last token mint failed: timed out"), (True, "")],
    ids=["refused-after-the-listing", "refused-before-the-listing"],
)
def test_the_entity_timeout_names_a_refused_mint_only_when_no_listing_followed_it(
    refused_first, mint_note, run_dir, monkeypatch
):
    token = "test-worker-token"
    refused = [TimeoutError("timed out")] * 119
    mints = script_mints(monkeypatch, [*refused, token] if refused_first else [token, *refused])
    commands = FakeCommands(started(run_dir) + [(exited(run_dir), OK)] * 121)
    http = FakeHttp(
        ready_and_listed(run_dir)[:4]
        + [topic_page(1, last_page(TOPICS[:3]))]
        + ready_and_listed(run_dir)[5:]
    )

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, FakeClock(0.0)))

    assert str(error.value) == (
        "entities not listed within 60s: topics missing "
        "[gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1], event types missing []" + mint_note
    )
    assert mints == []
    commands.assert_done()
    http.assert_done()


def test_a_mint_that_cannot_connect_is_a_failed_provisioning_probe(run_dir, monkeypatch):
    token = "test-worker-token"
    mints = script_mints(monkeypatch, [token] * 2 + [TimeoutError("timed out")] + [token] * 4)
    commands = FakeCommands(
        started(run_dir) + [(registry(run_dir), OK)] + [(exited(run_dir), OK)] * 2
    )
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(TOPICS[0], EVENT_TYPES[0]), NOT_PROVISIONED)]
        + provisioned_probes()
    )
    clock = FakeClock(0.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert clock.sleeps == [0.5] * 2
    assert mints == []
    commands.assert_done()
    http.assert_done()


def test_a_mint_that_never_connects_times_out_naming_the_topic_and_the_mint(run_dir, monkeypatch):
    # The attempt at 60s is at the deadline: it mints nothing.
    refused = ConnectionRefusedError(111, "Connection refused")
    mints = script_mints(monkeypatch, ["test-worker-token"] + [refused] * 120)
    commands = FakeCommands(
        started(run_dir) + [(registry(run_dir), OK)] + [(exited(run_dir), OK)] * 121
    )
    http = FakeHttp(ready_and_listed(run_dir))
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 not provisioned within 60s: "
        "token mint failed: [Errno 111] Connection refused"
    )
    assert clock.sleeps == [0.5] * 120
    assert mints == []
    commands.assert_done()
    http.assert_done()


class SlowProbes(FakeHttp):
    """Each provisioning probe takes 30 seconds of `clock`; every other request takes none."""

    def __init__(self, script: list, clock: FakeClock):
        super().__init__(script)
        self._clock = clock

    def post_json(self, url, body, headers=None, ca_pem=None):
        self._clock.now += 30.0
        return super().post_json(url, body, headers, ca_pem)


def test_a_provisioned_topic_passes_however_late_its_turn_comes(run_dir, monkeypatch):
    # The third topic's turn comes at 60s and the fourth's at 90s.
    mints = script_mints(monkeypatch, ["test-worker-token"] * 5)
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    clock = FakeClock(0.0)
    http = SlowProbes(ready_and_listed(run_dir) + provisioned_probes(), clock)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert json.loads((run_dir / "readiness.json").read_text())["provisioned_seconds"] == 120.0
    assert clock.sleeps == []
    assert mints == []
    commands.assert_done()
    http.assert_done()


def test_a_topic_not_provisioned_at_its_late_first_probe_is_not_probed_again(run_dir, monkeypatch):
    # The third topic's turn comes at 60s.
    mints = script_mints(monkeypatch, ["test-worker-token"] * 4)
    commands = FakeCommands(
        started(run_dir) + [(registry(run_dir), OK), (exited(run_dir), OK)]
    )
    clock = FakeClock(0.0)
    http = SlowProbes(
        ready_and_listed(run_dir)
        + provisioned_probes()[:2]
        + [(probe(TOPICS[2], EVENT_TYPES[4]), NOT_PROVISIONED)],
        clock,
    )

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "topic gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1 not provisioned within 60s: "
        '{"status": 503, "detail": "not provisioned yet"}'
    )
    assert clock.sleeps == []
    assert mints == []
    commands.assert_done()
    http.assert_done()


@pytest.mark.parametrize("wait", ["entities", "provisioning"])
def test_a_refused_mint_ends_either_wait_at_once(wait, run_dir, monkeypatch):
    refusal = TokenError("the token endpoint answered with status 401")
    if wait == "entities":
        mints = script_mints(monkeypatch, [refusal])
        commands = FakeCommands(started(run_dir))
        http = FakeHttp(ready_and_listed(run_dir)[:4])
    else:
        mints = script_mints(monkeypatch, ["test-worker-token", refusal])
        commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
        http = FakeHttp(ready_and_listed(run_dir))
    clock = FakeClock(0.0)

    with pytest.raises(TokenError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert error.value is refusal
    assert clock.sleeps == []
    assert mints == []
    commands.assert_done()
    http.assert_done()


@pytest.mark.parametrize(
    ("status", "attempts", "message"),
    [
        (
            500,
            1,
            "provisioning probe for topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 "
            "answered 500: sent Bearer <redacted>",
        ),
        (
            503,
            120,
            "topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 "
            "not provisioned within 60s: sent Bearer <redacted>",
        ),
    ],
    ids=["refused", "timed-out"],
)
def test_a_probe_answer_that_echoes_the_bearer_shows_a_marker_for_it(
    status, attempts, message, run_dir
):
    echo = HttpResponse(status, b"sent Bearer test-worker-token")
    commands = FakeCommands(
        started(run_dir)
        + [(registry(run_dir), OK)]
        + [(exited(run_dir), OK)] * (121 if status == 503 else 0)
    )
    http = FakeHttp(
        ready_and_listed(run_dir) + [(probe(TOPICS[0], EVENT_TYPES[0]), echo)] * attempts
    )

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, FakeClock(0.0)))

    assert str(error.value) == message
    commands.assert_done()
    http.assert_done()


def test_up_waits_for_the_keycloak_realm_before_the_broker(run_dir):
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
            (exited(run_dir), OK),
            (exited(run_dir), OK),
            (
                port(run_dir, "flight-control", "8087"),
                CommandResult(0, "0.0.0.0:49154\n", ""),
            ),
        ]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(503, b"")),
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(503, b"")),
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
        ]
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "docker compose port --index 1 flight-control 8087 answered '0.0.0.0:49154'"
    )
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        port(run_dir, "flight-control", "8087"),
    ]
    assert clock.sleeps == [0.5, 0.5]
    commands.assert_done()
    http.assert_done()


def test_a_keycloak_that_never_serves_the_realm_times_out_naming_it(run_dir):
    # 360 sleeps of 0.5s: the poll at 179.5s still sleeps, the poll at 180s refuses.
    polls = 361
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
        ]
        + [(exited(run_dir), OK)] * polls
    )
    http = FakeHttp(
        [(("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(503, b""))] * polls
    )
    clock = FakeClock(1000.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == "keycloak not ready within 180s (GET /realms/eb-perf)"
    assert clock.sleeps == [0.5] * 360
    assert clock.now == 1180.0
    commands.assert_done()
    http.assert_done()


def test_up_waits_for_flight_control_readyz_before_the_broker(run_dir):
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
            (port(run_dir, "flight-control", "8087"), PORT_FC),
            (exited(run_dir), OK),
            (port(run_dir, "policy", "8082"), PORT_POLICY),
            (
                port(run_dir, "eb-standalone-1", "8081"),
                CommandResult(0, "0.0.0.0:49153\n", ""),
            ),
        ]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(503, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
        ]
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "docker compose port --index 1 eb-standalone-1 8081 answered '0.0.0.0:49153'"
    )
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


def test_a_flight_control_that_never_answers_readyz_times_out_naming_it(run_dir):
    polls = 361
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
            (port(run_dir, "flight-control", "8087"), PORT_FC),
        ]
        + [(exited(run_dir), OK)] * polls
    )
    http = FakeHttp(
        [(("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b""))]
        + [(("GET", f"{FC_BASE}/readyz", None), HttpResponse(503, b""))] * polls
    )
    clock = FakeClock(1000.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "flight-control not ready within 180s on port 49154 (GET /readyz)"
    )
    assert clock.sleeps == [0.5] * 360
    assert clock.now == 1180.0
    commands.assert_done()
    http.assert_done()


def test_up_waits_for_every_policy_replica_readyz(run_dir):
    with_policy_replicas(run_dir, 2)
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
            (port(run_dir, "flight-control", "8087"), PORT_FC),
            (port(run_dir, "policy", "8082", index=1), PORT_POLICY),
            (
                port(run_dir, "policy", "8082", index=2),
                CommandResult(0, "127.0.0.1:49156\n", ""),
            ),
            (exited(run_dir), OK),
            (
                port(run_dir, "eb-standalone-1", "8081"),
                CommandResult(0, "0.0.0.0:49153\n", ""),
            ),
        ]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", "http://127.0.0.1:49155/readyz", None), HttpResponse(200, b"")),
            (("GET", "http://127.0.0.1:49156/readyz", None), HttpResponse(503, b"")),
            (("GET", "http://127.0.0.1:49155/readyz", None), HttpResponse(200, b"")),
            (("GET", "http://127.0.0.1:49156/readyz", None), HttpResponse(200, b"")),
        ]
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "docker compose port --index 1 eb-standalone-1 8081 answered '0.0.0.0:49153'"
    )
    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49156/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49156/readyz", None),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


def test_the_registry_assertion_passes_when_the_broker_log_names_no_excluded_event_type(
    run_dir,
):
    commands = FakeCommands(
        started(run_dir)
        + [
            (
                registry(run_dir),
                CommandResult(0, "07:00:00 INFO types registry: 8 event types\n", ""),
            )
        ]
    )
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert base == "http://127.0.0.1:49153"
    assert commands.calls[-1] == compose(
        run_dir, "logs", "--no-color", "eb-standalone-1"
    )
    assert json.loads((run_dir / "readiness.json").read_text())["event_types"] == sorted(
        EVENT_TYPES
    )
    commands.assert_done()
    http.assert_done()


def test_a_registry_of_two_event_types_passes_the_registry_assertion(run_dir):
    config = yaml.safe_load((run_dir / "flight-control.yaml").read_text())
    registry_config = config["gears"]["types-registry"]["config"]
    dropped = [*TOPICS[1:], *(f"gts://{event_type}" for event_type in EVENT_TYPES[2:])]
    registry_config["entities"] = [
        entity
        for entity in registry_config["entities"]
        if entity.get("id") not in dropped and entity.get("$id") not in dropped
    ]
    (run_dir / "flight-control.yaml").write_text(yaml.safe_dump(config))
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        ready_and_listed(run_dir)[:4]
        + [
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(TOPICS[:1])),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES[:2]),
            ),
            (probe(TOPICS[0], EVENT_TYPES[0]), PRODUCER_NOT_FOUND),
        ]
    )

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, FakeClock(0.0)))

    assert base == "http://127.0.0.1:49153"
    assert json.loads((run_dir / "readiness.json").read_text())["event_types"] == [
        "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~",
        "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
    ]
    commands.assert_done()
    http.assert_done()


def test_an_event_type_excluded_warning_fails_the_registry_assertion(run_dir):
    warning = (
        "2026-12-03T07:00:01.123456Z  WARN event-broker: event type excluded: it does not "
        "project id=gts.cf.core.events.event.v1~cf.perf.t0004.empty.v1~"
    )
    commands = FakeCommands(
        started(run_dir) + [(registry(run_dir), CommandResult(0, warning + "\n", ""))]
    )
    http = FakeHttp(ready_and_listed(run_dir))
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == f"the broker log names an excluded event type: {warning}"
    assert not (run_dir / "stack.json").exists()
    commands.assert_done()
    http.assert_done()


def test_a_probe_answering_event_type_not_found_fails_at_once(run_dir):
    body = (
        b'{"status": 404, "context": {"resource_type": "gts.cf.core.events.event_type.v1~", '
        b'"resource_name": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~"}}'
    )
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        ready_and_listed(run_dir) + [(probe(TOPICS[0], EVENT_TYPES[0]), HttpResponse(404, body))]
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "provisioning probe for topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 "
        'answered 404: {"status": 404, "context": {"resource_type": '
        '"gts.cf.core.events.event_type.v1~", '
        '"resource_name": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~"}}'
    )
    assert clock.sleeps == []
    assert not (run_dir / "stack.json").exists()
    commands.assert_done()
    http.assert_done()


def test_a_probe_404_without_a_json_body_fails_at_once(run_dir):
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(TOPICS[0], EVENT_TYPES[0]), HttpResponse(404, b"404 page not found"))]
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "provisioning probe for topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 "
        "answered 404: 404 page not found"
    )
    assert clock.sleeps == []
    commands.assert_done()
    http.assert_done()


def test_a_404_whose_context_is_null_fails_at_once(run_dir):
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(TOPICS[0], EVENT_TYPES[0]), HttpResponse(404, b'{"context": null}'))]
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "provisioning probe for topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 "
        'answered 404: {"context": null}'
    )
    assert clock.sleeps == []
    commands.assert_done()
    http.assert_done()


def test_a_404_whose_body_is_a_json_array_fails_at_once(run_dir):
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        ready_and_listed(run_dir) + [(probe(TOPICS[0], EVENT_TYPES[0]), HttpResponse(404, b"[]"))]
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "provisioning probe for topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 "
        "answered 404: []"
    )
    assert clock.sleeps == []
    commands.assert_done()
    http.assert_done()


def test_a_probe_body_that_is_not_utf8_is_reported_not_raised(run_dir):
    commands = FakeCommands(started(run_dir) + [(registry(run_dir), OK)])
    http = FakeHttp(
        ready_and_listed(run_dir) + [(probe(TOPICS[0], EVENT_TYPES[0]), HttpResponse(500, b"\xff"))]
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "provisioning probe for topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 "
        "answered 500: \ufffd"
    )
    assert clock.sleeps == []
    commands.assert_done()
    http.assert_done()


def test_a_503_naming_the_producer_resource_is_not_provisioned(run_dir):
    failed_probe = HttpResponse(
        503, b'{"context": {"resource_type": "gts.cf.core.events.producer.v1~"}}'
    )
    commands = FakeCommands(
        started(run_dir) + [(registry(run_dir), OK), (exited(run_dir), OK)]
    )
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(TOPICS[0], EVENT_TYPES[0]), failed_probe)]
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
        compose(run_dir, "logs", "--no-color", "eb-standalone-1"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


def test_a_connection_failure_during_provisioning_is_retried(run_dir):
    failed_probe = OSError("connection refused")
    commands = FakeCommands(
        started(run_dir) + [(registry(run_dir), OK), (exited(run_dir), OK)]
    )
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(TOPICS[0], EVENT_TYPES[0]), failed_probe)]
        + [(probe(t, EVENT_TYPES[2 * i]), PRODUCER_NOT_FOUND) for i, t in enumerate(TOPICS)]
    )
    clock = FakeClock(0.0)

    bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert http.calls == [
        ("GET", "https://127.0.0.1:8443/realms/eb-perf", None, ca_pem(run_dir)),
        ("GET", "http://127.0.0.1:49154/readyz", None),
        ("GET", "http://127.0.0.1:49155/readyz", None),
        ("GET", "http://127.0.0.1:49153/readyz", None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/topics",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        ("GET", "http://127.0.0.1:49153/event-broker/v1/event-types",
         {"limit": "200"}, {"Authorization": "Bearer test-worker-token"}, None),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        ),
        probe(
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        ),
    ]
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(run_dir, "up", "--detach", "--no-build"),
        port(run_dir, "flight-control", "8087"),
        port(run_dir, "policy", "8082"),
        port(run_dir, "eb-standalone-1", "8081"),
        compose(run_dir, "logs", "--no-color", "eb-standalone-1"),
        compose(run_dir, "ps", "--all", "--status", "exited", "--services"),
    ]
    assert clock.sleeps == [0.5]
    commands.assert_done()
    http.assert_done()


def test_a_connection_failure_until_the_timeout_names_it(run_dir):
    # The attempt at 60s is at the deadline: it sends nothing and keeps the last answer.
    polls = 121
    commands = FakeCommands(
        started(run_dir) + [(registry(run_dir), OK)] + [(exited(run_dir), OK)] * polls
    )
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(TOPICS[0], EVENT_TYPES[0]), OSError("connection refused"))] * (polls - 1)
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 not provisioned within 60s: "
        "connection failed: connection refused"
    )
    assert clock.sleeps == [0.5] * 120
    commands.assert_done()
    http.assert_done()


def test_a_topic_still_503_after_the_timeout_names_its_last_body(run_dir):
    # The attempt at 60s is at the deadline: it sends nothing and keeps the last answer.
    polls = 121
    commands = FakeCommands(
        started(run_dir) + [(registry(run_dir), OK)] + [(exited(run_dir), OK)] * polls
    )
    http = FakeHttp(
        ready_and_listed(run_dir)
        + [(probe(TOPICS[0], EVENT_TYPES[0]), NOT_PROVISIONED)] * (polls - 1)
    )
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "topic gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1 not provisioned within 60s: "
        '{"status": 503, "detail": "not provisioned yet"}'
    )
    assert clock.sleeps == [0.5] * 120
    commands.assert_done()
    http.assert_done()


def test_down_saves_every_service_log_then_removes_containers_and_volumes(run_dir, capsys):
    commands = FakeCommands(
        [
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "postgres"),
                CommandResult(0, "postgres log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "keycloak"),
                CommandResult(0, "keycloak log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "flight-control"),
                CommandResult(0, "flight-control log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "policy"),
                CommandResult(0, "policy log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
                CommandResult(0, "broker log\n", ""),
            ),
            (compose(run_dir, "down", "--volumes", "--remove-orphans"), OK),
        ]
    )

    code = perf.main(["down", str(run_dir)], stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == "down: eb-perf-00000000-0000-4000-8000-000000000001\n"
    assert captured.err == ""
    assert (run_dir / "logs" / "postgres.log").read_text() == "postgres log\n"
    assert (run_dir / "logs" / "keycloak.log").read_text() == "keycloak log\n"
    assert (run_dir / "logs" / "flight-control.log").read_text() == "flight-control log\n"
    assert (run_dir / "logs" / "policy.log").read_text() == "policy log\n"
    assert (run_dir / "logs" / "eb-standalone-1.log").read_text() == "broker log\n"
    assert commands.calls == [
        compose(run_dir, "logs", "--no-color", "--timestamps", "postgres"),
        compose(run_dir, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(run_dir, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(run_dir, "logs", "--no-color", "--timestamps", "policy"),
        compose(run_dir, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(run_dir, "down", "--volumes", "--remove-orphans"),
    ]
    commands.assert_done()


def test_a_failed_log_save_writes_stderr_and_down_still_runs(run_dir, capsys):
    commands = FakeCommands(
        [
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "postgres"),
                CommandResult(1, "", "no such service: postgres\n"),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "keycloak"),
                CommandResult(0, "keycloak log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "flight-control"),
                CommandResult(0, "flight-control log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "policy"),
                CommandResult(0, "policy log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
                CommandResult(0, "broker log\n", ""),
            ),
            (compose(run_dir, "down", "--volumes", "--remove-orphans"), OK),
        ]
    )

    code = perf.main(["down", str(run_dir)], stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == "down: eb-perf-00000000-0000-4000-8000-000000000001\n"
    assert (run_dir / "logs" / "postgres.log").read_text() == "no such service: postgres\n"
    assert (run_dir / "logs" / "keycloak.log").read_text() == "keycloak log\n"
    assert (run_dir / "logs" / "flight-control.log").read_text() == "flight-control log\n"
    assert (run_dir / "logs" / "policy.log").read_text() == "policy log\n"
    assert (run_dir / "logs" / "eb-standalone-1.log").read_text() == "broker log\n"
    commands.assert_done()


def test_a_log_with_non_utf8_bytes_is_saved_as_its_bytes_and_down_still_runs(run_dir, capsys):
    commands = FakeCommands(
        [
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "postgres"),
                CommandResult(0, "postgres log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "keycloak"),
                CommandResult(0, "keycloak log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "flight-control"),
                CommandResult(0, "flight-control log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "policy"),
                CommandResult(0, "policy log\n", ""),
            ),
            (
                compose(run_dir, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
                CommandResult(0, "a\udcffb", ""),
            ),
            (compose(run_dir, "down", "--volumes", "--remove-orphans"), OK),
        ]
    )

    code = perf.main(["down", str(run_dir)], stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == "down: eb-perf-00000000-0000-4000-8000-000000000001\n"
    assert captured.err == ""
    assert (run_dir / "logs" / "postgres.log").read_bytes() == b"postgres log\n"
    assert (run_dir / "logs" / "keycloak.log").read_text() == "keycloak log\n"
    assert (run_dir / "logs" / "flight-control.log").read_text() == "flight-control log\n"
    assert (run_dir / "logs" / "policy.log").read_text() == "policy log\n"
    assert (run_dir / "logs" / "eb-standalone-1.log").read_bytes() == b"a\xffb"
    assert commands.calls == [
        compose(run_dir, "logs", "--no-color", "--timestamps", "postgres"),
        compose(run_dir, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(run_dir, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(run_dir, "logs", "--no-color", "--timestamps", "policy"),
        compose(run_dir, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(run_dir, "down", "--volumes", "--remove-orphans"),
    ]
    commands.assert_done()


def test_down_still_removes_the_stack_when_saving_logs_fails(run_dir, capsys):
    (run_dir / "logs").write_text("")
    commands = FakeCommands([(compose(run_dir, "down", "--volumes", "--remove-orphans"), OK)])

    code = perf.main(["down", str(run_dir)], stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == "down: eb-perf-00000000-0000-4000-8000-000000000001\n"
    assert captured.err == (
        f"stack failed: saving logs failed: FileExistsError: [Errno 17] File exists: "
        f"'{run_dir}/logs'\n"
    )
    assert commands.calls == [compose(run_dir, "down", "--volumes", "--remove-orphans")]
    commands.assert_done()


def test_down_still_removes_the_stack_when_saving_logs_is_interrupted(run_dir, capsys, monkeypatch):
    def interrupted(run: Path, env: StackEnv) -> None:
        raise KeyboardInterrupt

    monkeypatch.setattr(perf, "save_logs", interrupted)
    commands = FakeCommands([(compose(run_dir, "down", "--volumes", "--remove-orphans"), OK)])

    with pytest.raises(KeyboardInterrupt):
        perf.main(["down", str(run_dir)], stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert captured.out == ""
    assert captured.err == ""
    assert commands.calls == [compose(run_dir, "down", "--volumes", "--remove-orphans")]
    commands.assert_done()


def test_down_without_a_compose_file_is_refused(tmp_path, capsys):
    commands = FakeCommands([])

    code = perf.main(["down", str(tmp_path)], stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == ""
    assert captured.err == f"stack failed: no compose.yaml in {tmp_path}\n"
    assert commands.calls == []


def test_a_failed_compose_down_fails_the_down_command(run_dir, capsys):
    commands = FakeCommands(
        [
            (compose(run_dir, "logs", "--no-color", "--timestamps", "postgres"), OK),
            (compose(run_dir, "logs", "--no-color", "--timestamps", "keycloak"), OK),
            (compose(run_dir, "logs", "--no-color", "--timestamps", "flight-control"), OK),
            (compose(run_dir, "logs", "--no-color", "--timestamps", "policy"), OK),
            (compose(run_dir, "logs", "--no-color", "--timestamps", "eb-standalone-1"), OK),
            (
                compose(run_dir, "down", "--volumes", "--remove-orphans"),
                CommandResult(1, "", "Cannot connect to the Docker daemon\n"),
            ),
        ]
    )

    code = perf.main(["down", str(run_dir)], stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == ""
    assert captured.err == (
        "stack failed: docker compose down failed with exit code 1: "
        "Cannot connect to the Docker daemon\n"
    )
    commands.assert_done()


def test_expected_entities_reads_topics_event_types_and_probe_types_from_the_broker_config():
    config = yaml.safe_load((SUITE / "config" / "flight-control.yaml").read_text())

    assert expected_entities(config) == Entities(
        topics=[
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
        ],
        event_types=[
            "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0002.empty.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0003.empty.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
            "gts.cf.core.events.event.v1~cf.perf.t0004.empty.v1~",
        ],
        probe_types={
            "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1": (
                "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~"
            ),
            "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1": (
                "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~"
            ),
            "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1": (
                "gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~"
            ),
            "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1": (
                "gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~"
            ),
        },
    )


def test_the_render_command_writes_every_env_file_its_compose_names(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands([])
    argv = ["render", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, FakeHttp([]), FakeClock(0.0)))

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == f"{out}\n"
    assert captured.err == ""
    compose_file = yaml.safe_load((out / "compose.yaml").read_text())
    assert compose_file["services"]["eb-standalone-1"]["env_file"] == ["./env/event-broker.env"]
    secret = read_run_secret(out)
    for process in ("event-broker", "flight-control", "policy"):
        path = out / "env" / f"{process}.env"
        assert path.read_text() == "".join(
            f"{name}={secret}\n" for name in PROCESS_SECRET_ENV[process]
        )
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert stat.S_IMODE((out / "env").stat().st_mode) == 0o700
    assert stat.S_IMODE((out / "toolkit_internal_secret").stat().st_mode) == 0o600
    commands.assert_done()


def test_up_writes_every_env_file_before_it_starts_the_stack(tmp_path, capsys):
    out = tmp_path / "run"
    seen: dict[str, tuple[bool, int | None]] = {}

    class RecordingCommands(FakeCommands):
        def stream(self, argv: list[str]) -> int:
            if argv[-3:] == ["up", "--detach", "--no-build"]:
                for process in ("event-broker", "flight-control", "policy"):
                    path = out / "env" / f"{process}.env"
                    seen[process] = (
                        path.is_file(),
                        stat.S_IMODE(path.stat().st_mode) if path.is_file() else None,
                    )
            return super().stream(argv)

    commands = RecordingCommands(
        failed_up_script(out) + [(compose(out, "down", "--volumes", "--remove-orphans"), OK)]
    )
    http = FakeHttp(
        [
            (
                ("GET", KEYCLOAK_REALM_URL, None, ca_pem(out)),
                ConnectionRefusedError(111, "Connection refused"),
            )
        ]
    )
    argv = ["up", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    code = perf.main(argv, stack_env(commands, http, FakeClock(0.0)))

    assert code == 1
    assert seen == {
        "event-broker": (True, 0o600),
        "flight-control": (True, 0o600),
        "policy": (True, 0o600),
    }
    commands.assert_done()
    http.assert_done()


def test_bring_up_sets_each_worker_secret_and_each_user_password_from_the_environment(
    run_dir, monkeypatch, realm_bootstrap
):
    monkeypatch.setattr(stack, "bootstrap_realm", realm_bootstrap)
    monkeypatch.setenv("KC_BOOTSTRAP_ADMIN_USERNAME", "perf-admin")
    monkeypatch.setenv("KC_BOOTSTRAP_ADMIN_PASSWORD", "admin-sentinel")
    for letter in "abcd":
        monkeypatch.setenv(f"EB_PERF_WORKER_{letter.upper()}_SECRET", f"worker-{letter}-sentinel")
    for tenant in range(1, 5):
        for user in range(1, 5):
            monkeypatch.setenv(f"EB_PERF_USER_{tenant}_{user}", f"user-{tenant}-{user}-sentinel")
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
            (
                port(run_dir, "flight-control", "8087"),
                CommandResult(0, "0.0.0.0:49154\n", ""),
            ),
        ]
    )
    token_url = "https://127.0.0.1:8443/realms/master/protocol/openid-connect/token"
    admin = "https://127.0.0.1:8443/admin/realms/eb-perf"
    bearer = {"Authorization": "Bearer admin-token"}
    ca = ca_pem(run_dir)
    clients = [
        ("eb-perf-worker-a", "cccccccc-cccc-4ccc-8ccc-cccccccccc01", "worker-a-sentinel"),
        ("eb-perf-worker-b", "cccccccc-cccc-4ccc-8ccc-cccccccccc02", "worker-b-sentinel"),
        ("eb-perf-worker-c", "cccccccc-cccc-4ccc-8ccc-cccccccccc03", "worker-c-sentinel"),
        ("eb-perf-worker-d", "cccccccc-cccc-4ccc-8ccc-cccccccccc04", "worker-d-sentinel"),
    ]
    users = [
        ("eb-perf-u1-1", "dddddddd-dddd-4ddd-8ddd-dddddddddd11", "user-1-1-sentinel"),
        ("eb-perf-u1-2", "dddddddd-dddd-4ddd-8ddd-dddddddddd12", "user-1-2-sentinel"),
        ("eb-perf-u1-3", "dddddddd-dddd-4ddd-8ddd-dddddddddd13", "user-1-3-sentinel"),
        ("eb-perf-u1-4", "dddddddd-dddd-4ddd-8ddd-dddddddddd14", "user-1-4-sentinel"),
        ("eb-perf-u2-1", "dddddddd-dddd-4ddd-8ddd-dddddddddd21", "user-2-1-sentinel"),
        ("eb-perf-u2-2", "dddddddd-dddd-4ddd-8ddd-dddddddddd22", "user-2-2-sentinel"),
        ("eb-perf-u2-3", "dddddddd-dddd-4ddd-8ddd-dddddddddd23", "user-2-3-sentinel"),
        ("eb-perf-u2-4", "dddddddd-dddd-4ddd-8ddd-dddddddddd24", "user-2-4-sentinel"),
        ("eb-perf-u3-1", "dddddddd-dddd-4ddd-8ddd-dddddddddd31", "user-3-1-sentinel"),
        ("eb-perf-u3-2", "dddddddd-dddd-4ddd-8ddd-dddddddddd32", "user-3-2-sentinel"),
        ("eb-perf-u3-3", "dddddddd-dddd-4ddd-8ddd-dddddddddd33", "user-3-3-sentinel"),
        ("eb-perf-u3-4", "dddddddd-dddd-4ddd-8ddd-dddddddddd34", "user-3-4-sentinel"),
        ("eb-perf-u4-1", "dddddddd-dddd-4ddd-8ddd-dddddddddd41", "user-4-1-sentinel"),
        ("eb-perf-u4-2", "dddddddd-dddd-4ddd-8ddd-dddddddddd42", "user-4-2-sentinel"),
        ("eb-perf-u4-3", "dddddddd-dddd-4ddd-8ddd-dddddddddd43", "user-4-3-sentinel"),
        ("eb-perf-u4-4", "dddddddd-dddd-4ddd-8ddd-dddddddddd44", "user-4-4-sentinel"),
    ]
    expected = [
        ("GET", KEYCLOAK_REALM_URL, None, ca),
        (
            "POST",
            token_url,
            {
                "grant_type": "password",
                "client_id": "admin-cli",
                "username": "perf-admin",
                "password": "admin-sentinel",
            },
            ca,
        )
    ]
    answers = [HttpResponse(200, b""), HttpResponse(200, b'{"access_token": "admin-token"}')]
    for client_id, uuid, secret in clients:
        rep = {
            "id": uuid,
            "clientId": client_id,
            "publicClient": False,
            "serviceAccountsEnabled": True,
            "clientAuthenticatorType": "client-secret",
            "protocolMappers": [{"name": "tenant_id"}],
        }
        expected += [
            ("GET", f"{admin}/clients", {"clientId": client_id}, bearer, ca),
            ("GET", f"{admin}/clients/{uuid}", {}, bearer, ca),
            (
                "PUT",
                f"{admin}/clients/{uuid}",
                {**rep, "secret": secret},
                bearer,
                ca,
            ),
        ]
        answers += [
            HttpResponse(200, json.dumps([{"id": uuid}]).encode()),
            HttpResponse(200, json.dumps(rep).encode()),
            HttpResponse(204, b""),
        ]
    for username, uuid, password in users:
        expected += [
            ("GET", f"{admin}/users", {"username": username}, bearer, ca),
            (
                "PUT",
                f"{admin}/users/{uuid}/reset-password",
                {"type": "password", "value": password, "temporary": False},
                bearer,
                ca,
            ),
            ("GET", f"{admin}/users/{uuid}", {}, bearer, ca),
        ]
    for username, uuid, _password in users:
        answers += [
            HttpResponse(200, json.dumps([{"id": uuid}]).encode()),
            HttpResponse(204, b""),
            HttpResponse(
                200,
                json.dumps(
                    {
                        "username": username,
                        "email": f"{username}@eb-perf.test",
                        "firstName": "Perf",
                        "lastName": "User",
                        "requiredActions": [],
                    }
                ).encode(),
            ),
        ]
    http = FakeHttp(list(zip(expected, answers)))
    clock = FakeClock(0.0)

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, clock))

    assert str(error.value) == (
        "docker compose port --index 1 flight-control 8087 answered '0.0.0.0:49154'"
    )
    assert http.calls == expected
    assert clock.sleeps == []
    commands.assert_done()
    http.assert_done()


def test_a_refused_keycloak_admin_write_is_raised_with_its_method_path_and_status(run_dir):
    url = (
        "https://127.0.0.1:8443/admin/realms/eb-perf/users/"
        "dddddddd-dddd-4ddd-8ddd-dddddddddd11/reset-password"
    )
    ca = ca_pem(run_dir)
    http = FakeHttp(
        [
            (
                ("PUT", url, {"value": "sentinel-value"}, {"Authorization": "Bearer admin"}, ca),
                HttpResponse(401, b'{"error": "invalid_client_credentials"}'),
            )
        ]
    )
    admin = stack._KeycloakAdmin(http, ca, ["sentinel-value"])

    with pytest.raises(StackError) as refused:
        admin.request(
            "PUT", url, json={"value": "sentinel-value"}, headers={"Authorization": "Bearer admin"}
        )

    assert str(refused.value) == (
        f'keycloak admin PUT {url} answered 401: {{"error": "invalid_client_credentials"}}'
    )
    assert "sentinel-value" not in str(refused.value)
    http.assert_done()


def test_an_admin_error_detail_keeps_only_allowlisted_keys_capped_at_200_chars(run_dir):
    url = (
        "https://127.0.0.1:8443/admin/realms/eb-perf/users/"
        "dddddddd-dddd-4ddd-8ddd-dddddddddd11/reset-password"
    )
    ca = ca_pem(run_dir)
    headers = {"Authorization": "Bearer admin"}
    bodies = [
        b'{"errorMessage": "m", "error_description": "d", "secret": "leak"}',
        json.dumps({"error": "a" * 300}).encode(),
        b"[]",
        b"not json",
        b"",
    ]
    http = FakeHttp(
        [
            (("PUT", url, {"value": "sentinel-value"}, headers, ca), HttpResponse(400, body))
            for body in bodies
        ]
    )
    admin = stack._KeycloakAdmin(http, ca, ["sentinel-value"])
    messages = []
    for _ in bodies:
        with pytest.raises(StackError) as refused:
            admin.request("PUT", url, json={"value": "sentinel-value"}, headers=headers)
        messages.append(str(refused.value))

    capped = json.dumps({"error": "a" * 300})[:200]
    assert messages == [
        f"keycloak admin PUT {url} answered 400: "
        + json.dumps({"errorMessage": "m", "error_description": "d"}),
        f"keycloak admin PUT {url} answered 400: {capped}",
        f"keycloak admin PUT {url} answered 400",
        f"keycloak admin PUT {url} answered 400",
        f"keycloak admin PUT {url} answered 400",
    ]
    assert "leak" not in messages[0]
    http.assert_done()


def test_a_bootstrap_value_error_becomes_a_stack_error(run_dir, monkeypatch, realm_bootstrap):
    monkeypatch.setattr(stack, "bootstrap_realm", realm_bootstrap)
    monkeypatch.setattr(stack, "_bootstrap_env_names", lambda plan: [])

    def refuse(plan, environ, admin):
        raise ValueError("user eb-perf-u1-1 is not login-ready: missing email")

    monkeypatch.setattr(stack, "apply_bootstrap", refuse)
    env = stack_env(FakeCommands([]), FakeHttp([]), FakeClock(0.0))

    with pytest.raises(StackError) as error:
        stack.bootstrap_realm(run_dir, env)

    assert str(error.value) == "user eb-perf-u1-1 is not login-ready: missing email"


def test_bring_up_refuses_a_missing_admin_variable_naming_it(run_dir, monkeypatch, realm_bootstrap):
    monkeypatch.setattr(stack, "bootstrap_realm", realm_bootstrap)
    monkeypatch.delenv("KC_BOOTSTRAP_ADMIN_USERNAME", raising=False)
    monkeypatch.setenv("KC_BOOTSTRAP_ADMIN_PASSWORD", "admin-sentinel")
    for letter in "abcd":
        monkeypatch.setenv(f"EB_PERF_WORKER_{letter.upper()}_SECRET", f"worker-{letter}-sentinel")
    for tenant in range(1, 5):
        for user in range(1, 5):
            monkeypatch.setenv(f"EB_PERF_USER_{tenant}_{user}", f"user-{tenant}-{user}-sentinel")
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(run_dir, "up", "--detach", "--no-build"), 0),
        ]
    )
    http = FakeHttp([(("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b""))])

    with pytest.raises(StackError) as error:
        bring_up(run_dir, RUN_ID, stack_env(commands, http, FakeClock(0.0)))

    assert str(error.value) == (
        "bootstrap needs environment variable KC_BOOTSTRAP_ADMIN_USERNAME, "
        "which is not set or empty"
    )
    assert http.calls == [("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir))]
    commands.assert_done()
    http.assert_done()


@pytest.mark.parametrize(
    "name",
    [
        "KC_BOOTSTRAP_ADMIN_USERNAME",
        "KC_BOOTSTRAP_ADMIN_PASSWORD",
        "EB_PERF_WORKER_D_SECRET",
        "EB_PERF_USER_4_4",
    ],
    ids=["admin-username", "admin-password", "worker-secret", "user-password"],
)
def test_an_empty_bootstrap_variable_is_refused_by_name_before_any_request(
    name, run_dir, monkeypatch, realm_bootstrap
):
    monkeypatch.setenv("KC_BOOTSTRAP_ADMIN_USERNAME", "perf-admin")
    monkeypatch.setenv("KC_BOOTSTRAP_ADMIN_PASSWORD", "admin-sentinel")
    for letter in "abcd":
        monkeypatch.setenv(f"EB_PERF_WORKER_{letter.upper()}_SECRET", f"worker-{letter}-sentinel")
    for tenant in range(1, 5):
        for user in range(1, 5):
            monkeypatch.setenv(f"EB_PERF_USER_{tenant}_{user}", f"user-{tenant}-{user}-sentinel")
    monkeypatch.setenv(name, "")
    http = FakeHttp([])

    with pytest.raises(StackError) as error:
        realm_bootstrap(run_dir, stack_env(FakeCommands([]), http, FakeClock(0.0)))

    assert str(error.value) == (
        f"bootstrap needs environment variable {name}, which is not set or empty"
    )
    assert http.calls == []


def with_one_login(run: Path, monkeypatch) -> None:
    """Gives `run` a profile of one tenant and one user, and the secrets that profile needs."""
    profile = yaml.safe_load((run / "profile.resolved.yaml").read_text())
    profile["auth"]["tenants"] = profile["auth"]["tenants"][:1]
    profile["auth"]["users"]["per_tenant"] = 1
    (run / "profile.resolved.yaml").write_text(yaml.safe_dump(profile))
    monkeypatch.setenv("KC_BOOTSTRAP_ADMIN_USERNAME", "perf-admin")
    monkeypatch.setenv("KC_BOOTSTRAP_ADMIN_PASSWORD", "admin-sentinel")
    monkeypatch.setenv("EB_PERF_WORKER_A_SECRET", "worker-sentinel")
    monkeypatch.setenv("EB_PERF_USER_1_1", "user-sentinel")


def bootstrap_requests(run: Path) -> list[tuple[tuple, HttpResponse]]:
    """Every request that sets the one worker secret and the one user password of a profile
    with one tenant and one user, with the answer that lets the next one follow."""
    admin = "https://127.0.0.1:8443/admin/realms/eb-perf"
    bearer = {"Authorization": "Bearer bearer-sentinel"}
    ca = ca_pem(run)
    return [
        (
            (
                "POST",
                "https://127.0.0.1:8443/realms/master/protocol/openid-connect/token",
                {
                    "grant_type": "password",
                    "client_id": "admin-cli",
                    "username": "perf-admin",
                    "password": "admin-sentinel",
                },
                ca,
            ),
            HttpResponse(200, b'{"access_token": "bearer-sentinel"}'),
        ),
        (
            ("GET", f"{admin}/clients", {"clientId": "eb-perf-worker-a"}, bearer, ca),
            HttpResponse(200, b'[{"id": "c1"}]'),
        ),
        (
            ("GET", f"{admin}/clients/c1", {}, bearer, ca),
            HttpResponse(200, b'{"id": "c1"}'),
        ),
        (
            (
                "PUT",
                f"{admin}/clients/c1",
                {"id": "c1", "secret": "worker-sentinel"},
                bearer,
                ca,
            ),
            HttpResponse(204, b""),
        ),
        (
            ("GET", f"{admin}/users", {"username": "eb-perf-u1-1"}, bearer, ca),
            HttpResponse(200, b'[{"id": "u1"}]'),
        ),
        (
            (
                "PUT",
                f"{admin}/users/u1/reset-password",
                {"type": "password", "value": "user-sentinel", "temporary": False},
                bearer,
                ca,
            ),
            HttpResponse(204, b""),
        ),
    ]


@pytest.mark.parametrize(
    ("refused", "echoed", "request_line"),
    [
        (
            0,
            "admin-sentinel",
            "POST https://127.0.0.1:8443/realms/master/protocol/openid-connect/token",
        ),
        (1, "bearer-sentinel", "GET https://127.0.0.1:8443/admin/realms/eb-perf/clients"),
        (3, "worker-sentinel", "PUT https://127.0.0.1:8443/admin/realms/eb-perf/clients/c1"),
        (
            5,
            "user-sentinel",
            "PUT https://127.0.0.1:8443/admin/realms/eb-perf/users/u1/reset-password",
        ),
    ],
    ids=["admin-password", "bearer", "worker-secret", "user-password"],
)
def test_a_refused_bootstrap_request_shows_a_marker_for_the_secret_it_echoes(
    refused, echoed, request_line, run_dir, monkeypatch, realm_bootstrap
):
    with_one_login(run_dir, monkeypatch)
    requests = bootstrap_requests(run_dir)[: refused + 1]
    body = {"errorMessage": f"perf-admin sent the value {echoed}"}
    requests[-1] = (requests[-1][0], HttpResponse(400, json.dumps(body).encode()))
    http = FakeHttp(requests)

    with pytest.raises(StackError) as error:
        realm_bootstrap(run_dir, stack_env(FakeCommands([]), http, FakeClock(0.0)))

    assert str(error.value) == (
        f"keycloak admin {request_line} answered 400: "
        '{"errorMessage": "perf-admin sent the value <redacted>"}'
    )
    http.assert_done()


class RealGets(FakeHttp):
    """Sends its GETs through the real HTTP class, over the system's CAs: the run has none."""

    def get_query(self, url, params, headers=None, *, ca_pem=None):
        return real_env().http.get_query(url, params, headers)


def test_a_bootstrap_bearer_that_is_no_legal_header_value_shows_in_no_message(
    run_dir, monkeypatch, realm_bootstrap
):
    with_one_login(run_dir, monkeypatch)
    token_request, _ = bootstrap_requests(run_dir)[0]
    answer = HttpResponse(200, b'{"access_token": "bearer-sentinel\\n"}')
    http = RealGets([(token_request, answer)])

    with pytest.raises(StackError) as error:
        realm_bootstrap(run_dir, stack_env(FakeCommands([]), http, FakeClock(0.0)))

    assert str(error.value) == (
        "GET https://127.0.0.1:8443/admin/realms/eb-perf/clients?clientId=eb-perf-worker-a "
        "was not sent: the URL or a header is not valid"
    )
    assert "bearer-sentinel" not in "".join(traceback.format_exception(error.value))
    http.assert_done()


@pytest.mark.parametrize(
    ("problem", "detail"),
    [
        (
            {"error_description": 'refused pass"word here'},
            '{"error_description": "refused <redacted> here"}',
        ),
        # The value covers characters 192 to 208 of the detail, so the cap falls inside it.
        (
            {"error": "a" * 180 + "crossing-sentinel" + "b" * 50},
            '{"error": "' + "a" * 180 + "<redacted",
        ),
        (
            {"error": "short and short-and-longer"},
            '{"error": "<redacted> and <redacted>"}',
        ),
        (
            {"error": ["short"], "errorMessage": {"value": "short"}, "error_description": "d"},
            '{"error_description": "d"}',
        ),
    ],
    ids=["escaped", "crossing-the-cap", "prefix-of-another", "not-a-string"],
)
def test_an_admin_error_detail_loses_every_secret_before_it_is_escaped_and_capped(
    problem, detail, run_dir
):
    url = "https://127.0.0.1:8443/admin/realms/eb-perf/clients/c1"
    ca = ca_pem(run_dir)
    headers = {"Authorization": "Bearer bearer-sentinel"}
    http = FakeHttp(
        [(("PUT", url, {}, headers, ca), HttpResponse(400, json.dumps(problem).encode()))]
    )
    secrets = ["short", 'pass"word', "short-and-longer", "crossing-sentinel"]
    admin = stack._KeycloakAdmin(http, ca, secrets)

    with pytest.raises(StackError) as error:
        admin.request("PUT", url, json={}, headers=headers)

    assert str(error.value) == f"keycloak admin PUT {url} answered 400: {detail}"
    http.assert_done()


def test_bring_up_bootstraps_the_realm_before_it_lists_entities(run_dir, monkeypatch):
    nothing_exited = (exited(run_dir), OK)
    commands = FakeCommands(
        started(run_dir) + [nothing_exited] * 3 + [(registry(run_dir), OK)] + [nothing_exited]
    )
    http = FakeHttp(
        [
            (("GET", KEYCLOAK_REALM_URL, None, ca_pem(run_dir)), HttpResponse(200, b"")),
            (("GET", f"{FC_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{POLICY_BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", f"{BASE}/readyz", None), ConnectionRefusedError(111, "Connection refused")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(503, b"")),
            (("GET", f"{BASE}/readyz", None), HttpResponse(200, b"")),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), last_page(TOPICS[:3])),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
            (("GET", TOPICS_URL, LISTING_PARAMS, LISTING_HEADERS, None), page(TOPICS[:2], "c2")),
            (
                ("GET", TOPICS_URL, {"limit": "200", "cursor": "c2"}, LISTING_HEADERS, None),
                last_page(TOPICS[2:]),
            ),
            (
                ("GET", EVENT_TYPES_URL, LISTING_PARAMS, LISTING_HEADERS, None),
                last_page(EVENT_TYPES),
            ),
            (probe(TOPICS[0], EVENT_TYPES[0]), NOT_PROVISIONED),
            (probe(TOPICS[0], EVENT_TYPES[0]), PRODUCER_NOT_FOUND),
            (probe(TOPICS[1], EVENT_TYPES[2]), PRODUCER_NOT_FOUND),
            (probe(TOPICS[2], EVENT_TYPES[4]), PRODUCER_NOT_FOUND),
            (probe(TOPICS[3], EVENT_TYPES[6]), PRODUCER_NOT_FOUND),
        ]
    )
    order = []
    monkeypatch.setattr(
        stack,
        "bootstrap_realm",
        lambda run_dir, env: order.append(len(http.calls)),
    )

    base = bring_up(run_dir, RUN_ID, stack_env(commands, http, FakeClock(100.0)))

    assert base == BASE
    assert order == [1]
    commands.assert_done()
    http.assert_done()
