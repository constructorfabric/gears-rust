#!/usr/bin/env python3
"""Tests for gear_run_smoke.sh, with a stand-in for `make`.

    python3 -m unittest discover -s tools/scripts/tests
"""

from __future__ import annotations

import os
import re
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "gear_run_smoke.sh"
ROOT = SCRIPT.parents[2]

# `make build` succeeds. `make run` prints the line cargo prints when it starts the
# binary, coloured as cargo colours it, and then becomes the server if there is one.
FAKE_MAKE = r"""#!/usr/bin/env bash
[ "$1" = run ] || exit 0
if [ "${CARGO_TERM_COLOR:-auto}" = always ]; then
  printf '\033[1m\033[92m     Running\033[0m `target/debug/server`\n'
else
  printf '     Running `target/debug/server`\n'
fi
[ -z "${FAKE_SERVER:-}" ] || exec "$FAKE_PYTHON" -c "$FAKE_SERVER"
"""

SERVER = """
import http.server, os
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
http.server.HTTPServer(("127.0.0.1", int(os.environ["FAKE_PORT"])), Handler).serve_forever()
"""


@unittest.skipIf(os.name == "nt", "the script needs process groups")
class GearRunSmokeTests(unittest.TestCase):
    def smoke(self, server: str) -> subprocess.CompletedProcess[str]:
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        with tempfile.TemporaryDirectory() as tmp:
            make = Path(tmp, "make")
            make.write_text(FAKE_MAKE, encoding="utf-8")
            make.chmod(0o755)
            env = {
                **os.environ,
                "PATH": f"{tmp}{os.pathsep}{os.environ['PATH']}",
                # What the nightly workflow sets.
                "CARGO_TERM_COLOR": "always",
                "HEALTH_URL": f"http://127.0.0.1:{port}/healthz",
                "HEALTH_TIMEOUT": "20",
                "COMPILE_TIMEOUT": "3",
                "FAKE_PORT": str(port),
                "FAKE_PYTHON": sys.executable,
                "FAKE_SERVER": server,
            }
            env.pop("GITHUB_STEP_SUMMARY", None)
            return subprocess.run(
                [str(SCRIPT), "oagw"],
                cwd=tmp, env=env, capture_output=True, text=True, timeout=90, check=False,
            )

    def test_the_launch_is_seen_when_ci_forces_cargo_color(self) -> None:
        result = self.smoke(SERVER)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("All gears passed.", result.stdout)

    def test_a_server_that_exits_fails_the_run(self) -> None:
        result = self.smoke("")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("server exited", result.stdout)


class HealthUrlTests(unittest.TestCase):
    def test_the_health_url_follows_the_quickstart_config(self) -> None:
        config = (ROOT / "config/quickstart.yaml").read_text(encoding="utf-8")
        gateway = config[config.index("\ngears:\n"):]
        gateway = gateway[gateway.index("\n  api-gateway:\n"):]
        address, prefix = (
            re.search(rf'^      {key}: "([^"]*)"$', gateway, re.MULTILINE).group(1)
            for key in ("bind_addr", "prefix_path")
        )
        for path in (SCRIPT, ROOT / ".github/workflows/gear-run-smoke-nightly.yml"):
            with self.subTest(path=path.name):
                urls = set(re.findall(r"http://[\w.:/-]+/healthz", path.read_text(encoding="utf-8")))
                self.assertEqual(urls, {f"http://{address}{prefix}/healthz"})


if __name__ == "__main__":
    unittest.main()
