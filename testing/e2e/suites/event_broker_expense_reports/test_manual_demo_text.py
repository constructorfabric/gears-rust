"""The manual demo's printed guide: its text, and that it prints no secret.

Runs `demo/manual.sh --print-only` from a copy of the demo folder next to a
`.env` of planted values, so the developer's own `.env` is never read and a
leaked value is one of the planted ones. Needs no Docker and no server.
"""

import shutil
import subprocess
from pathlib import Path

REPO = Path(__file__).resolve().parents[4]
EXAMPLE = REPO / "examples" / "event-broker-expense-reports"
EXPECTED = EXAMPLE / "deploy" / "compose" / "demo" / "manual.expected.txt"

PLANTED_SECRETS = {
    "ALICE_PASSWORD": "PlantedAlicePassword0000000000a1",
    "BOB_PASSWORD": "PlantedBobPassword00000000000b02",
    "CARA_PASSWORD": "PlantedCaraPassword0000000000c03",
    "WORKER_A_CLIENT_SECRET": "PlantedWorkerASecret000000000d04",
    "WORKER_B_CLIENT_SECRET": "PlantedWorkerBSecret000000000e05",
    "KEYCLOAK_ADMIN_PASSWORD": "PlantedKeycloakAdmin000000000f06",
    "POSTGRES_PASSWORD": "PlantedPostgresPassword00000g07x",
    "REPORTS_DB_PASSWORD": "PlantedReportsDbPassword0000h08x",
    "TYPES_REGISTRY_DB_PASSWORD": "PlantedTypesRegistryDb000000i09x",
    "TOOLKIT_INTERNAL_SECRET": "PlantedToolkitInternal000000j10x",
}
PLANTED_TOKEN = (
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJwbGFudGVkIn0.cGxhbnRlZC10b2tlbi1zaWduYXR1cmU"
)


def run_manual_demo(tmp_path: Path, *args: str) -> subprocess.CompletedProcess:
    """Runs a copy of the demo folder whose `.env` holds only planted values."""
    example = tmp_path / "ex"
    shutil.copytree(EXAMPLE / "deploy" / "compose" / "demo", example / "demo")
    lines = [f"{name}={value}\n" for name, value in PLANTED_SECRETS.items()]
    lines.append(f"PLANTED_TOKEN={PLANTED_TOKEN}\n")
    (example / ".env").write_text("".join(lines))
    return subprocess.run(
        ["bash", str(example / "demo" / "manual.sh"), *args],
        cwd=example,
        capture_output=True,
        text=True,
        timeout=30,
    )


def test_the_printed_manual_demo_equals_the_committed_text(tmp_path):
    run = run_manual_demo(tmp_path, "--print-only")

    assert (run.returncode, run.stdout, run.stderr) == (0, EXPECTED.read_text(), "")


def test_no_planted_password_or_secret_is_printed(tmp_path):
    run = run_manual_demo(tmp_path, "--print-only")

    planted = [*PLANTED_SECRETS.values(), PLANTED_TOKEN]
    found = [value for value in planted if value in run.stdout or value in run.stderr]
    assert (run.returncode, found) == (0, [])


def test_an_unknown_argument_prints_usage_and_exits_2(tmp_path):
    run = run_manual_demo(tmp_path, "--bogus")

    assert (run.returncode, run.stdout, run.stderr) == (
        2,
        "",
        "usage: ./demo/manual.sh [--print-only]\n",
    )


def test_a_failing_start_passes_its_exit_code_through_and_prints_no_guide(tmp_path):
    example = tmp_path / "ex"
    shutil.copytree(EXAMPLE / "deploy" / "compose" / "demo", example / "demo")
    run_sh = example / "run.sh"
    run_sh.write_text("#!/usr/bin/env bash\nexit 3\n")
    run_sh.chmod(0o755)
    run = subprocess.run(
        ["bash", str(example / "demo" / "manual.sh")],
        cwd=example,
        capture_output=True,
        text=True,
        timeout=30,
    )

    assert (run.returncode, run.stdout, run.stderr) == (
        3,
        "",
        "manual demo: the example did not become ready (run.sh exit 3); read next:"
        f" docker compose -f {example}/compose.yaml ps,"
        f" then docker compose -f {example}/compose.yaml logs\n",
    )
