"""Regressions: the `fips` and `rust` paths-filters and the per-feature Clippy jobs in ci.yml, the
nightly per-feature pass in clippy-nightly.yml, and the types-registry-db lane in gears-rust.mk."""
from pathlib import Path
import itertools
import json
import os
import re
import shutil
import subprocess
import tempfile
import tomllib
import unittest

from test_clippy_feature_ci import FINISHED, NOTE, ONE, ONE_ROW, TABLE, failure_log, missing

ROOT = Path(__file__).resolve().parents[3]
CI_YML = ROOT / ".github" / "workflows" / "ci.yml"
NIGHTLY_YML = ROOT / ".github" / "workflows" / "clippy-nightly.yml"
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


def job_expression(key, job="test-fips", workflow=CI_YML):
    """The `${{ }}` (or bare `if: >-`) expression under `key:` in a job, folded to one line."""
    lines = job_lines(job, workflow)
    i = next((i for i, l in enumerate(lines) if l.strip().startswith(f"{key}:")), None)
    if i is None:
        raise AssertionError(f"no {key}: in the {job} job")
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
    py = re.sub(r"\b(?:needs|github)\.[\w.-]+", lambda m: repr(ctx.get(m.group(0), "")), expr)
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


def job_lines(name, workflow=CI_YML):
    lines = workflow.read_text(encoding="utf-8").splitlines()
    start = lines.index(f"  {name}:")
    end = next((i for i in range(start + 1, len(lines)) if re.fullmatch(r"  [\w-]+:", lines[i])), len(lines))
    return lines[start:end]


def step(name):
    """`if:` and `run:` text of a test-fips step (comments dropped)."""
    lines = fips_job_lines()
    i = lines.index(f"      - name: {name}")
    end = next((j for j in range(i + 1, len(lines)) if lines[j].startswith("      - ")), len(lines))
    body = [l for l in lines[i + 1:end] if not l.strip().startswith("#")]
    cond = next((l.split("if:", 1)[1].strip() for l in body if l.strip().startswith("if:")), None)
    return cond, "\n".join(body)


def block(lines, header):
    """The lines nested under the line `header`, stripped; comments and blank lines are dropped."""
    if header not in lines:
        raise AssertionError(f"no line {header!r}")
    indent = len(header) - len(header.lstrip())
    body = []
    for line in lines[lines.index(header) + 1:]:
        text = line.strip()
        if text and len(line) - len(line.lstrip()) <= indent:
            break
        if text and not text.startswith("#"):
            body.append(text)
    return body


def step_lines(job, name, workflow=CI_YML):
    """The lines of the step `name` of a job."""
    lines = job_lines(job, workflow)
    header = f"      - name: {name}"
    if header not in lines:
        raise AssertionError(f"no step {name!r} in the {job} job")
    i = lines.index(header)
    end = next((j for j in range(i + 1, len(lines)) if lines[j].startswith("      - ")), len(lines))
    return lines[i:end]


def run_text(job, name, workflow=CI_YML):
    """The `run:` text of a step, without its indentation."""
    lines = step_lines(job, name, workflow)
    i = next((i for i, l in enumerate(lines) if l.startswith("        run:")), None)
    if i is None:
        raise AssertionError(f"no run: in the step {name!r}")
    value = lines[i].split("run:", 1)[1].strip()
    if value != "|":
        return value + "\n"
    body = []
    for line in lines[i + 1:]:
        if line.strip() and not line.startswith("          "):
            break
        body.append(line[10:])
    return "\n".join(body).rstrip("\n") + "\n"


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
                     f"{FILE_STORAGE}/src/bin/x.rs"]:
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


class RustFilterTests(unittest.TestCase):
    def test_any_file_of_a_workspace_crate_triggers_the_rust_filter(self):
        with open(ROOT / "Cargo.toml", "rb") as manifest:
            members = tomllib.load(manifest)["workspace"]["members"]
        self.assertNotEqual(members, [])
        # No extension, two depths: an entry narrowed to a file type, to `src/` or to one level fails.
        probes = [f"{m}/{p}" for m in members for p in ("build-input", "src/nested/build-input")]
        self.assertEqual([p for p in probes if not matches(p, "rust")], [])

    def test_files_outside_every_crate_do_not_trigger_the_rust_filter(self):
        for path in ["docs/arch/diagram.yaml",
                     "deploy/docker/oop-gear.Dockerfile",
                     "testing/e2e/suites/quota_enforcement/e2e.yaml",
                     "tools/scripts/coverage.py",
                     ".config/nextest.toml"]:
            self.assertFalse(matches(path, "rust"), path)

    def test_the_clippy_configuration_and_the_feature_scripts_trigger_the_rust_filter(self):
        paths = ["clippy.toml",
                 ".clippy.toml",
                 "tools/clippy.toml",
                 "testing/.clippy.toml",
                 "tools/scripts/clippy_feature_crates.py",
                 "tools/scripts/clippy_feature_ci.py",
                 "tools/scripts/tests/test_clippy_feature_crates.py",
                 "tools/scripts/tests/test_clippy_feature_ci.py"]
        self.assertEqual([p for p in paths if not matches(p, "rust")], [])


BASH = shutil.which("bash")
PLAN_JOB, RUNNER_JOB, REPORT_JOB = "clippy-features-plan", "clippy-features", "clippy-features-report"
PLAN_STEP = "Select the packages and the number of runners"
RUNNER_STEP = "cargo clippy, feature by feature"
REPORT_STEP = "List every failure"
NO_PLAN = '### Per-feature Clippy: no plan\n\nSee the log of the "Clippy features (plan)" job.\n'
REPRODUCE = "\nReproduce with a command of the list, or run `make clippy-features CLIPPY_AFFECTED=1`.\n"


class StepRunner:
    def run_step(self, job, name, cwd, env, workflow=CI_YML):
        """Run the `run:` text of a step as `shell: bash` does on GitHub."""
        self.assertIn("        shell: bash", step_lines(job, name, workflow))
        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "step.sh"
            script.write_text(run_text(job, name, workflow), encoding="utf-8")
            return subprocess.run([BASH, "--noprofile", "--norc", "-eo", "pipefail", str(script)], cwd=cwd,
                                  env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1", **env},
                                  capture_output=True, text=True, timeout=60)


class ClippyFeatureJobTests(StepRunner, unittest.TestCase):
    def test_the_clippy_job_leaves_the_per_feature_pass_to_the_runners(self):
        self.assertEqual(run_text("clippy", "cargo clippy"),
                         "tools/scripts/with_rust_annotations.sh make clippy CLIPPY_HACK_SELECT=\n")
        self.assertEqual([l for l in job_lines("clippy")
                          if re.search("cargo-hack|GEARS_HOOKS_BASE|fetch-depth", l)], [])

    def test_the_plan_runs_whenever_the_clippy_job_runs(self):
        self.assertEqual(job_expression("if", PLAN_JOB), job_expression("if", "clippy"))

    def test_the_runners_start_only_for_a_plan_with_partitions(self):
        for result, partitions, runs in (("success", '["1/1"]', True), ("success", "[]", False),
                                         ("failure", "", False), ("skipped", "", False)):
            ctx = {"needs.clippy-features-plan.result": result,
                   "needs.clippy-features-plan.outputs.partitions": partitions}
            self.assertEqual(bool(evaluate(job_expression("if", RUNNER_JOB), ctx)), runs, (result, partitions))

    def test_the_report_runs_whenever_the_plan_ran(self):
        for result, runs in (("success", True), ("failure", True), ("cancelled", True), ("skipped", False)):
            ctx = {"needs.clippy-features-plan.result": result}
            self.assertEqual(bool(evaluate(job_expression("if", REPORT_JOB), ctx)), runs, result)

    def test_a_failed_job_before_them_does_not_skip_the_runners_or_the_report(self):
        # Without a status function in the `if:`, GitHub adds `success()`.
        for job in (RUNNER_JOB, REPORT_JOB):
            self.assertEqual(job_expression("if", job).split(" && ")[0], "!cancelled()", job)

    def test_the_logs_reach_the_report_after_a_failure(self):
        upload = step_lines(RUNNER_JOB, "Upload the log for the list of failures")
        self.assertEqual([l for l in upload if l.startswith("        if:")], ["        if: ${{ !cancelled() }}"])
        download = step_lines(REPORT_JOB, "Download the logs of the runners")
        self.assertEqual([l for l in download if re.match(r" {8}(if|continue-on-error):", l)],
                         ["        if: ${{ needs.clippy-features.result != 'skipped' }}",
                          "        continue-on-error: true"])

    def test_the_jobs_pass_the_plan_on(self):
        plan, runner, report = (job_lines(job) for job in (PLAN_JOB, RUNNER_JOB, REPORT_JOB))
        self.assertEqual(block(plan, "    outputs:"), ["packages: ${{ steps.plan.outputs.packages }}",
                                                       "partitions: ${{ steps.plan.outputs.partitions }}"])
        self.assertEqual(block(runner, "    strategy:"), [
            "fail-fast: false", "matrix:",
            "partition: ${{ fromJSON(needs.clippy-features-plan.outputs.partitions) }}"])
        self.assertIn("    needs: changes", plan)
        self.assertIn("    needs: clippy-features-plan", runner)
        self.assertIn("    needs: [clippy-features-plan, clippy-features]", report)
        self.assertIn("        id: plan", step_lines(PLAN_JOB, PLAN_STEP))
        self.assertEqual(block(step_lines(PLAN_JOB, PLAN_STEP), "        env:"), [
            "GEARS_HOOKS_BASE: HEAD^1",
            "RELEASE_PR: ${{ startsWith(github.head_ref, 'release-plz-') && "
            "github.event.pull_request.head.repo.full_name == github.repository }}"])
        self.assertEqual(block(step_lines(RUNNER_JOB, RUNNER_STEP), "        env:"), [
            "PACKAGES: ${{ needs.clippy-features-plan.outputs.packages }}",
            "PARTITION: ${{ matrix.partition }}"])
        self.assertEqual(block(step_lines(REPORT_JOB, REPORT_STEP), "        env:"), [
            "PLAN_RESULT: ${{ needs.clippy-features-plan.result }}",
            "PARTITIONS: ${{ needs.clippy-features-plan.outputs.partitions }}",
            "RUNNERS_RESULT: ${{ needs.clippy-features.result }}"])
        upload = step_lines(RUNNER_JOB, "Upload the log for the list of failures")
        self.assertEqual(block(upload, "        with:"), [
            "name: clippy-features-${{ strategy.job-index }}",
            "path: ${{ runner.temp }}/clippy-features/*.log",
            "if-no-files-found: warn", "retention-days: 14"])
        download = step_lines(REPORT_JOB, "Download the logs of the runners")
        self.assertEqual(block(download, "        with:"), [
            "pattern: clippy-features-*", "merge-multiple: true", "path: ${{ runner.temp }}/clippy-features"])

    @unittest.skipUnless(os.name == "posix" and BASH, "runs the step with bash")
    def test_the_plan_step_fails_without_a_plan(self):
        for stub, passes, output in (('print("packages=-p a")\nprint(\'partitions=["1/1"]\')\n', True,
                                      'packages=-p a\npartitions=["1/1"]\n'),
                                     ("raise SystemExit(1)\n", False, "")):
            with self.subTest(passes=passes), tempfile.TemporaryDirectory() as tmp:
                scripts = Path(tmp) / "tools" / "scripts"
                scripts.mkdir(parents=True)
                (scripts / "clippy_feature_ci.py").write_text(stub, encoding="utf-8")
                github_output = Path(tmp) / "output"
                github_output.write_text("", encoding="utf-8")
                result = self.run_step(PLAN_JOB, PLAN_STEP, tmp, {"GITHUB_OUTPUT": str(github_output)})
                self.assertEqual(result.returncode == 0, passes, result.stderr)
                self.assertEqual(github_output.read_text(encoding="utf-8"), output)
                self.assertEqual(result.stdout, output)

    @unittest.skipUnless(os.name == "posix" and BASH, "runs the step with bash")
    def test_a_manual_run_and_the_release_pr_plan_the_whole_workspace(self):
        for event, release_pr, arguments in (("pull_request", "false", ["plan"]), ("push", "false", ["plan"]),
                                             ("pull_request", "true", ["plan", "--workspace"]),
                                             ("workflow_dispatch", "false", ["plan", "--workspace"])):
            with self.subTest(event=event, release_pr=release_pr), tempfile.TemporaryDirectory() as tmp:
                scripts = Path(tmp) / "tools" / "scripts"
                scripts.mkdir(parents=True)
                (scripts / "clippy_feature_ci.py").write_text("import sys\nprint(sys.argv[1:])\n", encoding="utf-8")
                result = self.run_step(PLAN_JOB, PLAN_STEP, tmp,
                                       {"GITHUB_OUTPUT": str(Path(tmp) / "output"), "GITHUB_EVENT_NAME": event,
                                        "RELEASE_PR": release_pr})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, f"{arguments}\n")

    @unittest.skipUnless(os.name == "posix" and BASH, "runs the step with bash")
    def test_a_runner_saves_its_log_and_keeps_the_exit_status(self):
        for status in (0, 1):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as tmp:
                scripts = Path(tmp) / "tools" / "scripts"
                scripts.mkdir(parents=True)
                wrapper = scripts / "with_rust_annotations.sh"
                wrapper.write_text('#!/bin/sh\nprintf \'%s\\n\' "$@" > args\necho "on stdout"\n'
                                   f'echo "on stderr" >&2\nexit {status}\n', encoding="utf-8")
                wrapper.chmod(0o755)
                result = self.run_step(RUNNER_JOB, RUNNER_STEP, tmp,
                                       {"RUNNER_TEMP": tmp, "PACKAGES": "-p a -p b", "PARTITION": "2/3"})
                self.assertEqual(result.returncode, status, result.stderr)
                log = Path(tmp) / "clippy-features" / "2.log"
                self.assertEqual(log.read_text(encoding="utf-8"), "on stdout\non stderr\n")
                self.assertEqual((Path(tmp) / "args").read_text(encoding="utf-8").splitlines(), [
                    "make", "clippy-features", "CLIPPY_HACK_SELECT=", "CLIPPY_HACK_CRATES=-p a -p b",
                    "CLIPPY_HACK_ARGS=--partition 2/3"])

    @unittest.skipUnless(os.name == "posix" and BASH, "runs the step with bash")
    def test_the_report_passes_only_when_every_runner_finished_without_a_failure(self):
        two = '["1/2", "2/2"]'
        failed = failure_log(ONE)
        no_failures = "### Per-feature Clippy: no failures\n"
        incomplete = "### Per-feature Clippy: incomplete\n" + missing(2, 2) + REPRODUCE
        # plan result, partitions, runners result, logs (None: no folder), exit status, summary
        cases = (
            ("failure", "", "skipped", None, 1, NO_PLAN),
            ("success", "", "skipped", None, 1, NO_PLAN),
            ("success", "[]", "skipped", None, 0, "### Per-feature Clippy: no crate to check\n"),
            ("success", two, "success", (FINISHED, FINISHED), 0, no_failures),
            ("success", two, "failure", (FINISHED, failed), 1,
             "### Per-feature Clippy: 1 failure\n\n" + TABLE + ONE_ROW + NOTE + REPRODUCE),
            ("success", two, "failure", (FINISHED, None), 1, incomplete),
            ("success", two, "success", (FINISHED, None), 1, incomplete),
            ("success", two, "failure", (FINISHED, FINISHED), 1,
             no_failures + "\nA runner failed outside the per-feature pass; see its log.\n"),
            ("success", two, "skipped", None, 1,
             "### Per-feature Clippy: incomplete\n" + missing(1, 2) + missing(2, 2) + REPRODUCE),
            ("failure", "[]", "skipped", None, 1, NO_PLAN),
        )
        for row, (plan, partitions, runners, logs, status, text) in enumerate(cases, 1):
            with self.subTest(row=row), tempfile.TemporaryDirectory() as tmp:
                if logs is not None:
                    directory = Path(tmp) / "clippy-features"
                    directory.mkdir()
                    for number, log in enumerate(logs, 1):
                        if log is not None:
                            (directory / f"{number}.log").write_text(log, encoding="utf-8")
                summary = Path(tmp) / "summary"
                summary.write_text("", encoding="utf-8")
                result = self.run_step(REPORT_JOB, REPORT_STEP, ROOT, {
                    "RUNNER_TEMP": tmp, "GITHUB_STEP_SUMMARY": str(summary), "PLAN_RESULT": plan,
                    "PARTITIONS": partitions, "RUNNERS_RESULT": runners})
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(summary.read_text(encoding="utf-8"), text)
                self.assertEqual(result.stdout, text)


DEEP_JOB, DEEP_REPORT_JOB = "clippy-deep", "clippy-deep-report"
DEEP_STEP = "cargo clippy (full feature matrix)"


class ClippyNightlyTests(StepRunner, unittest.TestCase):
    def test_the_nightly_splits_the_pass_over_eight_runners(self):
        strategy = block(job_lines(DEEP_JOB, NIGHTLY_YML), "    strategy:")
        self.assertEqual(strategy, [
            "fail-fast: false", "matrix:",
            'partition: ["1/8", "2/8", "3/8", "4/8", "5/8", "6/8", "7/8", "8/8"]'])
        parts = json.loads(strategy[-1].removeprefix("partition: "))
        self.assertEqual(parts, [f"{runner}/8" for runner in range(1, 9)])
        report = run_text(DEEP_REPORT_JOB, REPORT_STEP, NIGHTLY_YML)
        self.assertEqual(re.findall(r"--runners (\S+)", report), [str(len(parts))])
        self.assertEqual(block(step_lines(DEEP_JOB, DEEP_STEP, NIGHTLY_YML), "        env:"),
                         ["PARTITION: ${{ matrix.partition }}"])

    @unittest.skipUnless(os.name == "posix" and BASH, "runs the step with bash")
    def test_a_nightly_runner_saves_its_log_and_keeps_the_exit_status(self):
        for status in (0, 1):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as tmp:
                scripts = Path(tmp) / "tools" / "scripts"
                scripts.mkdir(parents=True)
                wrapper = scripts / "with_rust_annotations.sh"
                wrapper.write_text('#!/bin/sh\nprintf \'%s\\n\' "$@" > args\necho "on stdout"\n'
                                   f'echo "on stderr" >&2\nexit {status}\n', encoding="utf-8")
                wrapper.chmod(0o755)
                result = self.run_step(DEEP_JOB, DEEP_STEP, tmp, {"RUNNER_TEMP": tmp, "PARTITION": "2/8"},
                                       NIGHTLY_YML)
                self.assertEqual(result.returncode, status, result.stderr)
                log = Path(tmp) / "clippy-deep" / "2.log"
                self.assertEqual(log.read_text(encoding="utf-8"), "on stdout\non stderr\n")
                self.assertEqual((Path(tmp) / "args").read_text(encoding="utf-8").splitlines(), [
                    "make", "clippy-features", "CLIPPY_HACK_SELECT=", "CLIPPY_HACK_CRATES=--workspace",
                    "CLIPPY_HACK_ARGS=--partition 2/8"])

    @unittest.skipUnless(os.name == "posix" and BASH, "runs the step with bash")
    def test_the_nightly_report_passes_only_when_every_runner_finished_without_a_failure(self):
        incomplete = "### Per-feature Clippy: incomplete\n"
        # logs of the 8 runners (None: no log; no tuple: no folder), exit status, summary
        cases = (
            ((FINISHED,) * 8, 0, "### Per-feature Clippy: no failures\n"),
            ((FINISHED,) * 4 + (failure_log(ONE),) + (FINISHED,) * 3, 1,
             "### Per-feature Clippy: 1 failure\n\n" + TABLE + ONE_ROW + NOTE),
            ((FINISHED,) * 2 + (None,) + (FINISHED,) * 5, 1, incomplete + missing(3, 8)),
            (None, 1, incomplete + "".join(missing(runner, 8) for runner in range(1, 9))),
        )
        for row, (logs, status, text) in enumerate(cases, 1):
            with self.subTest(row=row), tempfile.TemporaryDirectory() as tmp:
                if logs is not None:
                    directory = Path(tmp) / "clippy-deep"
                    directory.mkdir()
                    for number, log in enumerate(logs, 1):
                        if log is not None:
                            (directory / f"{number}.log").write_text(log, encoding="utf-8")
                summary = Path(tmp) / "summary"
                summary.write_text("", encoding="utf-8")
                result = self.run_step(DEEP_REPORT_JOB, REPORT_STEP, ROOT, {
                    "RUNNER_TEMP": tmp, "GITHUB_STEP_SUMMARY": str(summary)}, NIGHTLY_YML)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(summary.read_text(encoding="utf-8"), text)
                self.assertEqual(result.stdout, text)

    def test_the_nightly_logs_reach_the_report_after_a_failure(self):
        report = job_lines(DEEP_REPORT_JOB, NIGHTLY_YML)
        self.assertEqual([l for l in report if re.match(r" {4}(needs|if):", l)],
                         ["    needs: clippy-deep", "    if: ${{ !cancelled() }}"])
        upload = step_lines(DEEP_JOB, "Upload the log for the list of failures", NIGHTLY_YML)
        self.assertEqual([l for l in upload if l.startswith("        if:")], ["        if: ${{ !cancelled() }}"])
        self.assertEqual(block(upload, "        with:"), [
            "name: clippy-deep-${{ strategy.job-index }}",
            "path: ${{ runner.temp }}/clippy-deep/*.log",
            "if-no-files-found: warn", "retention-days: 14"])
        download = step_lines(DEEP_REPORT_JOB, "Download the logs of the runners", NIGHTLY_YML)
        self.assertEqual([l for l in download if re.match(r" {8}(if|continue-on-error):", l)],
                         ["        continue-on-error: true"])
        self.assertEqual(block(download, "        with:"), [
            "pattern: clippy-deep-*", "merge-multiple: true", "path: ${{ runner.temp }}/clippy-deep"])

    def test_a_slow_pass_fails_before_github_cancels_its_job(self):
        for workflow, job, name in ((CI_YML, RUNNER_JOB, RUNNER_STEP), (NIGHTLY_YML, DEEP_JOB, DEEP_STEP)):
            with self.subTest(workflow=workflow.name):
                self.assertEqual([l for l in step_lines(job, name, workflow) if "timeout-minutes:" in l],
                                 ["        timeout-minutes: 330"])
                self.assertEqual([l for l in job_lines(job, workflow) if l.startswith("    timeout-minutes:")], [])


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

    def test_consumer_scope_keeps_the_file_storage_commands(self):
        # The consumers leg exists for these two: neither may depend on FIPS_SCOPE.
        cond, run = step("Check FIPS sidecar configuration")
        self.assertIsNone(cond)
        self.assertIn("cargo check --locked -p cf-gears-file-storage --bin sidecar --features toolkit/fips", run)
        cond, run = step("Test native FIPS consumers")
        self.assertEqual(cond, "runner.os != 'Windows'")
        first = next(l.strip() for l in run.splitlines() if l.strip().startswith(("cargo", "if ")))
        self.assertEqual(first, "cargo test --locked -p cf-gears-file-storage --features toolkit/fips --lib --bin sidecar")


class StepReferenceTests(unittest.TestCase):
    """GitHub reads an unknown `steps.<id>` as an empty value, so a condition on it is false and the step
    is skipped without an error."""

    def test_every_step_reference_has_a_step_with_that_id_in_its_job(self):
        for workflow in sorted(CI_YML.parent.glob("*.yml")):
            lines = workflow.read_text(encoding="utf-8").splitlines()
            jobs = [m.group(1) for l in lines[lines.index("jobs:"):] if (m := re.fullmatch(r"  ([\w-]+):", l))]
            for job in jobs:
                with self.subTest(workflow=workflow.name, job=job):
                    body = [l for l in job_lines(job, workflow) if not l.strip().startswith("#")]
                    ids = {m.group(1) for l in body if (m := re.fullmatch(r"(?:      - |        )id: ([\w-]+)", l))}
                    used = {m for l in body for m in re.findall(r"\bsteps\.([\w-]+)\.(?:outcome|conclusion|outputs)\b", l)}
                    self.assertEqual(used - ids, set())


class ReleasePrTests(unittest.TestCase):
    """The release-plz PR also runs the unit tests of the nightly on macOS and Windows."""

    def test_only_the_release_pr_of_this_repository_runs_them(self):
        repo = "constructorfabric/gears-rust"
        expr = job_expression("if", "test-release-pr").replace("startsWith(", "str.startswith(")
        for event, branch, head_repo, runs in (
                ("pull_request", "release-plz-2026-12-25T01-27-33Z", repo, True),
                ("pull_request", "fix/something", repo, False),
                ("pull_request", "release-plz-2026-12-25T01-27-33Z", "someone/gears-rust", False),
                ("push", "", "", False), ("workflow_dispatch", "", "", False)):
            ctx = {"github.event_name": event, "github.head_ref": branch, "github.repository": repo,
                   "github.event.pull_request.head.repo.full_name": head_repo}
            self.assertEqual(bool(evaluate(expr, ctx)), runs, (event, branch, head_repo))

    def test_it_runs_the_systems_of_the_nightly(self):
        nightly = CI_YML.parent / "macos-windows-tests.yml"
        self.assertEqual(block(job_lines("test-release-pr"), "    strategy:"),
                         block(job_lines("test", nightly), "    strategy:"))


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
