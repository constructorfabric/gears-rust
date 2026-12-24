"""Regressions: the `fips` paths-filter in ci.yml and the types-registry-db lane in gears-rust.mk."""
from pathlib import Path
import itertools
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[3]
CI_YML = ROOT / ".github" / "workflows" / "ci.yml"
MAKE = shutil.which("make")
FILE_STORAGE = "gears/file-storage/file-storage"
REGISTRY_CRATE = ROOT / "gears" / "system" / "types-registry" / "types-registry"


def fips_globs(name="fips"):
    """The `<name>:` globs of the `Detect changed paths` filters block (no YAML parser in the stdlib).

    Every line of the list must be a glob item or a comment: an unparsed line fails the test
    instead of being skipped.
    """
    lines = CI_YML.read_text(encoding="utf-8").splitlines()
    start = next(i for i, l in enumerate(lines) if l.strip() == "- name: Detect changed paths")
    block = next(i for i in range(start, len(lines)) if lines[i].strip() == "filters: |")
    key = next(i for i in range(block + 1, len(lines)) if lines[i].strip() == f"{name}:")
    indent = len(lines[key]) - len(lines[key].lstrip())
    globs = []
    for line in lines[key + 1:]:
        text = line.strip()
        if not text or text.startswith("#"):  # comments at any indent stay inside the list
            continue
        if len(line) - len(line.lstrip()) <= indent:
            break
        item = re.fullmatch(r"""- (?:'([^']+)'|"([^"]+)"|([^'"\s#]+))(?:\s+#.*)?""", text)
        if not item:
            raise AssertionError(f"unparsed line in the {name} filter: {line!r}")
        globs.append(next(g for g in item.groups() if g))
    return globs


def glob_regex(glob):
    """picomatch-like (dot: true): `**` is a globstar only as a whole path segment; elsewhere it
    behaves like `*` and stays inside one segment."""
    out, i = "", 0
    while i < len(glob):
        whole = glob.startswith("**", i) and (i == 0 or glob[i - 1] == "/")
        if whole and glob.startswith("**/", i):
            out, i = out + "(?:.*/)?", i + 3
        elif whole and i + 2 == len(glob):
            out, i = out + ".*", i + 2
        elif glob[i] == "*":
            while i < len(glob) and glob[i] == "*":
                i += 1
            out += "[^/]*"
        else:
            out, i = out + re.escape(glob[i]), i + 1
    return re.compile(out + r"\Z")


def matches(path, name="fips"):
    return any(glob_regex(glob).match(path) for glob in fips_globs(name))


def fips_job_lines():
    """Lines of the `test-fips` job, up to the next job."""
    return job_lines("test-fips")


def job_expression(key):
    """The `${{ }}` (or bare `if: >-`) expression under `key:` in the test-fips job, folded to one line."""
    lines = fips_job_lines()
    i = next(i for i, l in enumerate(lines) if l.strip().startswith(f"{key}:"))
    indent = len(lines[i]) - len(lines[i].lstrip())
    body = []
    for line in lines[i + 1:]:
        if line.strip() and len(line) - len(line.lstrip()) <= indent:
            break
        if not line.strip().startswith("#"):
            body.append(line.strip())
    text = " ".join(body)
    m = re.fullmatch(r"\$\{\{(.*)\}\}", text)
    return m.group(1) if m else text


def evaluate(expr, ctx):
    """Evaluate the subset of GitHub expression syntax the job uses: `&&`/`||` return operands like
    Python's and/or, missing outputs are ''."""
    py = re.sub(r"\b(?:needs|github)\.[\w.]+", lambda m: repr(ctx.get(m.group(0), "")), expr)
    py = (py.replace("&&", " and ").replace("||", " or ").replace("fromJSON(", "json.loads(")
            .replace("cancelled()", "False"))
    py = re.sub(r"!(?!=)", " not ", py)
    return eval(py, {"json": json})  # noqa: S307 -- our own workflow text


FILTERS = ("fips", "fips_consumers", "deps", "ci")


def pr_ctx(**outputs):
    """A successful `changes` job: paths-filter emits 'true' or 'false' (a truthy string) for every filter."""
    ctx = {"github.event_name": "pull_request", "needs.changes.result": "success"}
    ctx.update({f"needs.changes.outputs.{k}": "true" if outputs.get(k) else "false" for k in FILTERS})
    return ctx


def job_lines(name):
    lines = CI_YML.read_text(encoding="utf-8").splitlines()
    start = lines.index(f"  {name}:")
    end = next(i for i in range(start + 1, len(lines)) if re.fullmatch(r"  [\w-]+:", lines[i]))
    return lines[start:end]


def step(name):
    """`if:` and `run:` text of a test-fips step (comments dropped)."""
    lines = fips_job_lines()
    i = lines.index(f"      - name: {name}")
    end = next((j for j in range(i + 1, len(lines)) if lines[j].startswith("      - ")), len(lines))
    body = [l for l in lines[i + 1:end] if not l.strip().startswith("#")]
    cond = next((l.split("if:", 1)[1].strip() for l in body if l.strip().startswith("if:")), None)
    return cond, "\n".join(body)


class FipsFilterTests(unittest.TestCase):
    def test_glob_semantics(self):
        self.assertTrue(glob_regex("a/**").match("a/b/c.rs"))
        self.assertTrue(glob_regex("a/**/c.rs").match("a/c.rs"))
        self.assertFalse(glob_regex("a/b**").match("a/b/c.rs"))
        self.assertTrue(glob_regex("libs/rustls-*/**").match("libs/rustls-x/src/lib.rs"))

    def test_globs_are_parsed(self):
        self.assertGreater(len(fips_globs()), 5)

    def test_native_fips_consumers_trigger_the_filter(self):
        for path in [*(f"libs/{lib}/src/lib.rs" for lib in (
                         "toolkit-security", "toolkit-auth", "toolkit", "toolkit-http", "toolkit-http-proxy",
                         "toolkit-contract", "toolkit-contract-macros", "toolkit-macro-model",
                         "rustls-provider")),
                     f"{FILE_STORAGE}/src/infra/signed_url/provider.rs",
                     f"{FILE_STORAGE}/src/infra/signed_url/signed_url_tests.rs",
                     f"{FILE_STORAGE}/src/infra/content/hash.rs",
                     f"{FILE_STORAGE}/src/infra/content/hash_mode.rs",
                     f"{FILE_STORAGE}/src/infra/content/hash_tests.rs",
                     f"{FILE_STORAGE}/src/infra/content/hash_mode_tests.rs",
                     f"{FILE_STORAGE}/Cargo.toml",
                     f"{FILE_STORAGE}/src/bin/x.rs",
                     "gears/credstore/credstore/Cargo.toml",
                     "gears/credstore/credstore/src/domain/secret/fence.rs"]:
            self.assertTrue(matches(path), path)

    def test_unrelated_rust_files_do_not_trigger_the_filter(self):
        for path in [f"{FILE_STORAGE}/src/infra/content/other.rs",
                     "gears/bss/orders/orders/src/lib.rs"]:
            self.assertFalse(matches(path), path)

    def test_every_glob_matches_an_existing_file(self):
        files = subprocess.run(["git", "ls-files"], cwd=ROOT, capture_output=True, text=True,
                               check=True).stdout.splitlines()
        for name in ("fips", "fips_consumers"):
            for glob in fips_globs(name):
                regex = glob_regex(glob)
                self.assertTrue(any(regex.match(f) for f in files), f"stale {name} glob: {glob}")

    def test_file_storage_callers_trigger_the_consumers_filter(self):
        for path in [f"{FILE_STORAGE}/src/domain/data_plane.rs",
                     f"{FILE_STORAGE}/src/domain/idempotency.rs",
                     f"{FILE_STORAGE}/src/infra/backend/s3_tests.rs",
                     f"{FILE_STORAGE}/src/api/rest/handlers.rs",
                     f"{FILE_STORAGE}/src/gear.rs"]:
            self.assertTrue(matches(path, "fips_consumers"), path)
            self.assertFalse(matches(path), f"{path} must not pull in the macOS leg")
        for path in [f"{FILE_STORAGE}/README.md", f"{FILE_STORAGE}/tests/multipart_test.rs",
                     "gears/bss/orders/orders/src/lib.rs"]:
            self.assertFalse(matches(path, "fips_consumers"), path)

    def test_consumers_output_is_exported(self):
        # An active mapping inside `changes.outputs`, not a commented-out one elsewhere.
        text = "\n".join(job_lines("changes"))
        self.assertRegex(text, r"(?m)^      fips_consumers: \$\{\{ steps\.filter\.outputs\.fips_consumers \}\}$")


class FipsJobRoutingTests(unittest.TestCase):
    FULL = ["ubuntu-latest", "macos-latest", "windows-latest"]

    def route(self, ctx):
        runs = evaluate(job_expression("if"), ctx)
        os_list = evaluate(job_expression("os"), ctx) if runs else None
        scope = evaluate(job_expression("FIPS_SCOPE"), ctx) if runs else None
        return runs, os_list, scope

    def test_pull_request_routing(self):
        cases = {
            (): (False, None, None),
            ("fips_consumers",): (True, ["ubuntu-latest"], "consumers"),
            ("fips",): (True, self.FULL, "full"),
            ("fips", "fips_consumers"): (True, self.FULL, "full"),
            ("deps",): (True, ["ubuntu-latest", "windows-latest"], "full"),
            ("ci",): (True, ["ubuntu-latest", "windows-latest"], "full"),
            ("deps", "fips_consumers"): (True, ["ubuntu-latest", "windows-latest"], "full"),
        }
        for outputs, want in cases.items():
            self.assertEqual(self.route(pr_ctx(**{o: True for o in outputs})), want, outputs)

    def test_macos_only_with_the_narrow_filter_on_pull_requests(self):
        for combo in itertools.product([False, True], repeat=4):
            outputs = dict(zip(("fips", "fips_consumers", "deps", "ci"), combo))
            runs, os_list, _ = self.route(pr_ctx(**outputs))
            if runs:
                self.assertEqual("macos-latest" in os_list, outputs["fips"], outputs)

    def test_dispatch_and_failed_detection_run_everything(self):
        for ctx in ({"github.event_name": "workflow_dispatch", "needs.changes.result": "success"},
                    {"github.event_name": "pull_request", "needs.changes.result": "failure"},
                    {"github.event_name": "push", "needs.changes.result": "failure"}):
            self.assertEqual(self.route(ctx), (True, self.FULL, "full"), ctx)

    def test_push_routing(self):
        def push(**outputs):
            return {**pr_ctx(**outputs), "github.event_name": "push"}
        self.assertEqual(self.route(push()), (False, None, None))
        for outputs in ({"fips": True}, {"deps": True}, {"ci": True}, {"ci": True, "fips_consumers": True}):
            self.assertEqual(self.route(push(**outputs)), (True, self.FULL, "full"), outputs)
        self.assertEqual(self.route(push(fips_consumers=True)), (True, ["ubuntu-latest"], "consumers"))

    def test_scope_gates_the_non_consumer_commands(self):
        self.assertEqual(step("FIPS tests (Linux / aws-lc-fips)")[0], "runner.os == 'Linux' && env.FIPS_SCOPE == 'full'")
        _, run = step("Test native FIPS consumers")
        self.assertRegex(run, r'if \[ "\$FIPS_SCOPE" = full \]; then\n\s+cargo test --locked -p cf-gears-credstore')

    def test_consumer_scope_keeps_the_file_storage_commands(self):
        # The consumers leg exists for these two: neither may depend on FIPS_SCOPE.
        cond, run = step("Check FIPS sidecar configuration")
        self.assertIsNone(cond)
        self.assertIn("cargo check --locked -p cf-gears-file-storage --bin sidecar --features toolkit/fips", run)
        cond, run = step("Test native FIPS consumers")
        self.assertEqual(cond, "runner.os != 'Windows'")
        first = next(l.strip() for l in run.splitlines() if l.strip().startswith(("cargo", "if ")))
        self.assertEqual(first, "cargo test --locked -p cf-gears-file-storage --features toolkit/fips --lib --bin sidecar")


@unittest.skipUnless(MAKE, "GNU Make is required to expand lane_args_*")
class TypesRegistryLaneTests(unittest.TestCase):
    def test_lane_selects_backends_test_binaries(self):
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe.mk"
            probe.write_text('print-lane:\n\t@printf "%s\\n" "$(lane_args_types-registry-db)"\n',
                             encoding="utf-8")
            lane = subprocess.run([MAKE, "-s", "--no-print-directory", "-f", "Makefile", "-f", str(probe),
                                   "print-lane"], cwd=ROOT, env={**os.environ, "GEARS_NO_HOOKS": "1"},
                                  capture_output=True, text=True, check=True).stdout
        # Exact match: the union of the `it` modules and standalone `*_backends_test` binaries.
        # Any edit to the lane must be reflected here on purpose.
        self.assertEqual(lane.strip(), "-p cf-gears-types-registry --features integration "
                         "-E '(binary(=it) & test(/^[a-z0-9_]+_backends_test::/)) | binary(/_backends_test$/)'")


class BackendsTestContractTests(unittest.TestCase):
    def test_backends_test_binaries_are_gated_on_integration(self):
        tests_dir = REGISTRY_CRATE / "tests"
        self.assertTrue(tests_dir.is_dir(), f"{tests_dir} moved: update the types-registry-db lane")
        for path in tests_dir.glob("*_backends_test.rs"):
            self.assertTrue(path.read_text(encoding="utf-8").startswith('#![cfg(feature = "integration")]'),
                            path.name)


if __name__ == "__main__":
    unittest.main()
