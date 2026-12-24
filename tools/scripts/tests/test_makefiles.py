"""Check the make help script, the repository make files and the gears.mk library contract."""
from contextlib import redirect_stderr, redirect_stdout
import io
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import types
import unittest

ROOT = Path(__file__).resolve().parents[3]
GEARS_MK = ROOT / ".gears-dna" / "gears.mk"
MAKE = shutil.which("make")


def load_help_module():
    """Load the help script that gears.mk embeds between `define gears_help_py` and `endef`."""
    text = GEARS_MK.read_text(encoding="utf-8")
    body = text.split("define gears_help_py\n", 1)[1].split("\nendef\n", 1)[0]
    module = types.ModuleType("make_help")
    sys.modules["make_help"] = module  # dataclasses look the module up
    exec(compile(body, "gears.mk (gears_help_py)", "exec"), module.__dict__)
    return module


help_module = load_help_module()


def clean_env():
    """Environment without an outer make's flags and command-line variables.

    Also drops the gears.mk settings that CI exports (NEXTEST_PROFILE=ci,
    JUNIT_DIR=...) and CLIPPY_AFFECTED, so the tests see the make files' defaults.
    """
    env = dict(os.environ)
    for name in ("MAKEFLAGS", "MFLAGS", "MAKELEVEL", "MAKEOVERRIDES", "GNUMAKEFLAGS",
                 "NEXTEST_PROFILE", "JUNIT_DIR", "CLIPPY_AFFECTED"):
        env.pop(name, None)
    return env


OPENSSL_VARS = ("OPENSSL_DIR", "OPENSSL_INCLUDE_DIR", "OPENSSL_LIB_DIR", "PKG_CONFIG_PATH")


def write_stubs(bin_dir, log, *, host, os_name, pkg_config_rc, brew_prefixes=None):
    """Put recording stubs for rustc, uname, pkg-config, cargo, rustup and (optionally) brew in bin_dir."""
    bin_dir.mkdir(parents=True, exist_ok=True)
    stubs = {
        "rustc": f'printf "host: {host}\\n"',
        "uname": f'printf "{os_name}\\n"',
        "pkg-config": f'echo "pkg-config $*" >> "{log}"; exit {pkg_config_rc}',
        "cargo": f'echo "cargo $*" >> "{log}"',
        "rustup": f'echo "rustup $*" >> "{log}"',
    }
    if brew_prefixes is not None:
        cases = "".join(f'  {formula}) echo "{prefix}" ;;\n' for formula, prefix in brew_prefixes.items())
        stubs["brew"] = f'echo "brew $*" >> "{log}"\ncase "$2" in\n{cases}  *) exit 1 ;;\nesac'
    for name, body in stubs.items():
        path = bin_dir / name
        path.write_text("#!/bin/sh\n" + body + "\n", encoding="utf-8")
        path.chmod(0o755)


def openssl_free_env(bin_dir):
    """clean_env() without OpenSSL settings, with the stubs first on a minimal PATH."""
    env = clean_env()
    for name in list(env):
        if name.endswith(OPENSSL_VARS):
            env.pop(name)
    env["PATH"] = f"{bin_dir}{os.pathsep}/usr/bin{os.pathsep}/bin"
    return env


@unittest.skipIf(os.name == "nt", "POSIX shell stubs")
class CheckOpensslScriptTests(unittest.TestCase):
    SCRIPT = ROOT / "tools/scripts/check_openssl.sh"

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="gears openssl ")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.bin, self.log = self.root / "bin", self.root / "calls.log"

    def run_check(self, *, host="x86_64-unknown-linux-gnu", os_name="Linux", pkg_config_rc=1,
                  brew_prefixes=None, **env_overrides):
        write_stubs(self.bin, self.log, host=host, os_name=os_name, pkg_config_rc=pkg_config_rc,
                    brew_prefixes=brew_prefixes)
        env = openssl_free_env(self.bin)
        env["OPENSSL_CHECK_ROOT"] = str(self.root / "fs")
        env.update(env_overrides)
        result = subprocess.run(["sh", str(self.SCRIPT)], env=env, text=True, capture_output=True)
        calls = self.log.read_text(encoding="utf-8") if self.log.exists() else ""
        return result, calls

    def test_fails_with_hints_when_nothing_is_found(self):
        result, calls = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("pkg-config --exists openssl", calls)
        self.assertIn("sudo apt-get install pkg-config libssl-dev", result.stdout)
        self.assertIn("Alternatively, set OPENSSL_DIR", result.stdout)

    def test_pkg_config_is_enough(self):
        result, _ = self.run_check(pkg_config_rc=0)
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_generic_openssl_dir_skips_probing(self):
        result, calls = self.run_check(OPENSSL_DIR="/custom")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(calls, "")

    def test_target_prefixed_openssl_dir_is_recognized(self):
        result, calls = self.run_check(X86_64_UNKNOWN_LINUX_GNU_OPENSSL_DIR="/custom")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(calls, "")

    def test_include_and_lib_dirs_mix_prefixed_and_generic(self):
        result, _ = self.run_check(X86_64_UNKNOWN_LINUX_GNU_OPENSSL_INCLUDE_DIR="/inc", OPENSSL_LIB_DIR="/lib")
        self.assertEqual(result.returncode, 0, result.stdout)
        result, _ = self.run_check(OPENSSL_INCLUDE_DIR="/inc")
        self.assertEqual(result.returncode, 1, result.stdout)

    def test_prefix_for_another_target_is_ignored(self):
        result, _ = self.run_check(AARCH64_APPLE_DARWIN_OPENSSL_DIR="/custom")
        self.assertEqual(result.returncode, 1, result.stdout)

    def test_darwin_well_known_homebrew_location_needs_no_pkg_config(self):
        (self.root / "fs/opt/homebrew/opt/openssl@3").mkdir(parents=True)
        result, calls = self.run_check(host="aarch64-apple-darwin", os_name="Darwin")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertNotIn("pkg-config", calls)

    def test_darwin_brew_prefix_is_used_as_a_fallback(self):
        prefix = self.root / "cellar/openssl@3.0"
        prefix.mkdir(parents=True)
        result, calls = self.run_check(host="x86_64-apple-darwin", os_name="Darwin",
                                       brew_prefixes={"openssl@3.0": str(prefix)})
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("brew --prefix openssl@3.0", calls)
        self.assertNotIn("pkg-config", calls)

    def test_darwin_macports_location_is_recognized(self):
        (self.root / "fs/opt/local/include/openssl").mkdir(parents=True)
        result, _ = self.run_check(host="x86_64-apple-darwin", os_name="Darwin")
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_darwin_without_any_installation_fails_with_brew_hint(self):
        result, calls = self.run_check(host="aarch64-apple-darwin", os_name="Darwin", brew_prefixes={})
        self.assertEqual(result.returncode, 1)
        self.assertIn("brew --prefix openssl@3", calls)
        self.assertIn("pkg-config --exists openssl", calls)
        self.assertIn("brew install openssl@3 pkg-config", result.stdout)


class MakeHelpTests(unittest.TestCase):
    def test_help_lists_all_modules_in_order_without_duplicate_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            first, second = root / "first.mk", root / "second.mk"
            first.write_text("# -------- Build --------\n# Build the server.\nbuild:\n", encoding="utf-8")
            second.write_text("# -------- Tests --------\n# Run tests.\ntest:\n", encoding="utf-8")
            output = io.StringIO()
            with redirect_stdout(output):
                help_module.generate_help(first, second, first)
            text = output.getvalue()
            self.assertLess(text.index("Build:"), text.index("Tests:"))
            self.assertEqual(text.count("Build the server."), 1)
            self.assertIn("Run tests.", text)

    def test_existing_single_file_interface_still_works(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Makefile"
            path.write_text("# Run checks.\ncheck:\n", encoding="utf-8")
            output = io.StringIO()
            with redirect_stdout(output):
                help_module.main(["help", str(path)])
            self.assertIn("Run checks.", output.getvalue())

    def test_help_skips_define_blocks(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Makefile"
            path.write_text("# A macro.\ndefine macro\n# Inside the macro.\nelse:\nendef\n# Real target.\nreal:\n",
                            encoding="utf-8")
            output = io.StringIO()
            with redirect_stdout(output):
                help_module.generate_help(path, params=[])
            text = output.getvalue()
            self.assertIn("real", text)
            self.assertNotIn("else", text)

    def test_target_help_prints_the_whole_comment_block_and_its_parameters(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Makefile"
            path.write_text("# Run checks.\n## Details on a second line.\ncheck:\n\n# Build.\nbuild:\n", encoding="utf-8")
            params = help_module.parse_params(
                "MODE=<mode>\tcheck build\tHow to run.\ta b\n"
                "ONLY=1\tcheck\tFor check only.\t\n"
                "OTHER=1\tbuild\tFor build only.\t\n")
            output = io.StringIO()
            with redirect_stdout(output):
                code = help_module.generate_help(path, target="check", params=params)
            text = output.getvalue()
            self.assertEqual(code, 0)
            self.assertIn("Details on a second line.", text)
            self.assertNotIn("For build only.", text)
            self.assertIn("Values: a b", text)
            self.assertLess(text.index("ONLY=1"), text.index("MODE=<mode>"))  # specific parameters first

    def test_target_help_rejects_an_unknown_target(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Makefile"
            path.write_text("# Run checks.\ncheck:\n", encoding="utf-8")
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                self.assertEqual(help_module.generate_help(path, target="nope", params=[]), 1)


@unittest.skipUnless(MAKE, "GNU Make is required")
class RepositoryMakeTests(unittest.TestCase):
    """The make files of this repository: Makefile (driver), gears-rust.mk and .gears-dna/gears.mk."""

    FILES = ("Makefile", "gears-rust.mk", ".gears-dna/gears.mk")

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="gears make includes ")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for name in self.FILES:
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, self.root / name)

    def make(self, *arguments):
        # Stub parse-time metadata only. Runtime scope fixes belong to the CI change.
        return subprocess.run([MAKE, "--no-print-directory", "EXAMPLE_SERVER_ALL_FEATURES=fixture",
                               "GEAR_PKGS=-p fixture", 'PYTHON_BOOTSTRAP="' + Path(sys.executable).as_posix() + '"',
                               *arguments], cwd=self.root, env=clean_env(), text=True, encoding="utf-8",
                              errors="replace", capture_output=True)

    def test_default_run_skips_postgres_orders_but_keeps_products(self):
        # Enabling the test policy feature also pulls Orders back in transitively.
        result = self.make("-n", "run", "GEAR=", "PRESET=",
                           "EXAMPLE_SERVER_ALL_FEATURES=bss-orders bss-orders-test-authz bss-products")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("--features bss-products ", result.stdout)
        self.assertNotIn("bss-orders", result.stdout)

    def test_only_unscoped_all_checks_quickstart_readiness(self):
        # Skip the prerequisites so the fixture only needs the Makefiles.
        for gear in ("", "bss-products"):
            with self.subTest(gear=gear):
                result = self.make("-n", "-o", "check", "-o", "test-integration",
                                   "-o", "e2e-local", "-o", "openapi", "all", f"GEAR={gear}")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual("ci.py quickstart-smoke" in result.stdout, not gear)

    def clippy_commands(self, *arguments):
        result = self.make("-n", "clippy", *arguments)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return [line for line in result.stdout.splitlines() if line.startswith(("cargo ", "pkgs="))]

    def test_clippy_takes_the_feature_pass_packages_from_the_changed_crates_script(self):
        commands = self.clippy_commands("GEAR=")
        selection = [line for line in commands if line.startswith("pkgs=")]
        self.assertEqual(len(selection), 1, commands)
        self.assertIn("tools/scripts/clippy_feature_crates.py)", selection[0])
        self.assertEqual([line for line in commands if line.startswith("cargo hack clippy -p")], [])

    def test_clippy_affected_widens_the_feature_pass_selection(self):
        script = "tools/scripts/clippy_feature_crates.py"
        for value, call in (("", f"{script})"), ("1", f"{script} --affected)")):
            with self.subTest(CLIPPY_AFFECTED=value):
                commands = self.clippy_commands("GEAR=", f"CLIPPY_AFFECTED={value}")
                selection = [line for line in commands if line.startswith("pkgs=")]
                self.assertEqual(len(selection), 1, commands)
                self.assertIn(call, selection[0])

    def test_clippy_features_uses_the_selection_and_exclusions_of_clippy(self):
        result = self.make("-n", "clippy-features", "GEAR=", "CLIPPY_AFFECTED=1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        selection = [line for line in result.stdout.splitlines() if line.startswith("pkgs=")]
        self.assertEqual(len(selection), 1, result.stdout)
        self.assertIn("tools/scripts/clippy_feature_crates.py --affected)", selection[0])
        self.assertIn("--exclude-features _any-backend", selection[0])

    def test_gear_scoped_clippy_runs_no_feature_pass_when_the_selection_is_empty(self):
        self.assertEqual(self.clippy_commands("GEAR=x", "CLIPPY_HACK_SELECT="),
                         ["cargo clippy -p fixture --all-targets --all-features -- -D warnings"])

    def test_help_uses_all_files_without_creating_a_virtual_environment(self):
        result = self.make("help")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for target in ("fmt", "test-integration", "bench-toolkit-db-outbox", "e2e-local", "coverage", "build"):
            self.assertIn(target, result.stdout)
        self.assertFalse((self.root / ".venv").exists())
        self.assertNotIn("pip install", result.stdout)
        # Library sections first, then the repository's own.
        self.assertLess(result.stdout.index("Code safety checks:"), result.stdout.index("Main targets:"))
        # Parameter values come from the make variables the targets use; library parameters first.
        parameters = result.stdout[result.stdout.index("Parameters"):]
        for text in ('LANE="<lane> ..."', "oagw-db", "PRESET=<preset>", "oop-example", "DB=<db>", "GEAR=<gear>"):
            self.assertIn(text, parameters)
        self.assertLess(parameters.index("GEAR=<gear>"), parameters.index('LANE="<lane> ..."'))

    def test_target_help_shows_the_description_and_parameters(self):
        result = self.make("help-test-integration")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("defined in gears-rust.mk", result.stdout)
        self.assertIn('LANE="<lane> ..."', result.stdout)
        self.assertIn("toolkit-db-sqlite", result.stdout)
        self.assertNotIn("PRESET=", result.stdout)

        library = self.make("help-test")
        self.assertEqual(library.returncode, 0, library.stdout + library.stderr)
        self.assertIn("defined in .gears-dna/gears.mk", library.stdout)

        unknown = self.make("help-no-such-target")
        self.assertNotEqual(unknown.returncode, 0)
        self.assertIn("No help for 'no-such-target'", unknown.stderr)

    def test_junit_report_is_read_from_the_nextest_store_not_the_target_dir(self):
        # nextest writes reports under the workspace's target/nextest even when
        # CARGO_TARGET_DIR points elsewhere.
        result = self.make("-n", "test-integration", "LANE=toolkit-db-sqlite", "CARGO_TARGET_DIR=/elsewhere")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('junit="target/nextest/default/junit.xml"', result.stdout)
        self.assertIn(f'"{Path(sys.executable).as_posix()}" tools/scripts/junit_enrich.py', result.stdout)

    def test_make_file_change_invalidates_setup_stamp(self):
        now = time.time()
        for name in self.FILES:
            os.utime(self.root / name, (now - 30, now - 30))
        stamp = self.root / ".setup-stamp"
        stamp.touch()
        os.utime(stamp, (now - 20, now - 20))
        current = self.make("-q", ".setup-stamp")
        self.assertEqual(current.returncode, 0, current.stdout + current.stderr)
        os.utime(self.root / ".gears-dna/gears.mk", (now - 10, now - 10))
        stale = self.make("-q", ".setup-stamp")
        self.assertEqual(stale.returncode, 1, stale.stdout + stale.stderr)

    def test_setup_checks_openssl_before_installing_cargo_geiger(self):
        result = self.make("-n", "-B", ".setup-stamp")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertLess(result.stdout.index("sh tools/scripts/check_openssl.sh"), result.stdout.index("cargo install cargo-geiger"))
        self.assertIn(".setup-stamp: export PKG_CONFIG_PATH", (ROOT / "gears-rust.mk").read_text(encoding="utf-8"))

    def run_setup_with_stubbed_tools(self, **env_overrides):
        """Run the real .setup-stamp recipe with cargo, rustup and OpenSSL probes stubbed."""
        script = self.root / "tools/scripts/check_openssl.sh"
        script.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / "tools/scripts/check_openssl.sh", script)
        bin_dir, log = self.root / "stub-bin", self.root / "calls.log"
        write_stubs(bin_dir, log, host="x86_64-unknown-linux-gnu", os_name="Linux", pkg_config_rc=1)
        env = openssl_free_env(bin_dir)
        env.update(env_overrides)
        result = subprocess.run([MAKE, "--no-print-directory", "-B", ".setup-stamp"], cwd=self.root, env=env,
                                text=True, encoding="utf-8", errors="replace", capture_output=True)
        return result, log.read_text(encoding="utf-8") if log.exists() else ""

    @unittest.skipIf(os.name == "nt", "POSIX shell stubs")
    def test_setup_stops_before_cargo_geiger_without_openssl(self):
        result, calls = self.run_setup_with_stubbed_tools()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("cargo install lychee", calls)
        self.assertNotIn("cargo install cargo-geiger", calls)
        self.assertIn("libssl-dev", result.stdout)

    @unittest.skipIf(os.name == "nt", "POSIX shell stubs")
    def test_setup_reaches_cargo_geiger_with_openssl_dir(self):
        result, calls = self.run_setup_with_stubbed_tools(OPENSSL_DIR="/custom/openssl")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("cargo install cargo-geiger", calls)

    def test_aggregate_targets_accept_extra_prerequisites(self):
        (self.root / "extra.mk").write_text("ci: project-check\nproject-check:\n\t@echo project-check\n", encoding="utf-8")
        result = self.make("-f", "Makefile", "-f", "extra.mk", "-n", "ci")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for command in ("cargo fmt", "cargo clippy", "cargo nextest", "cargo deny", "cargo gears lint", "echo project-check"):
            self.assertIn(command, result.stdout)

    def test_gear_scoped_openapi_builds_a_focused_server(self):
        # The docs targets read GEAR_HAS_SERVER_FEATURE in ifeq, so gears-rust.mk
        # must define them after its GEAR= scope section.
        result = self.make("-n", ".example-server-build", "GEAR=file-parser", "EXAMPLE_SERVER_ALL_FEATURES=file-parser")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("cargo build --bin cf-gears-example-server --no-default-features --features file-parser,", result.stdout)
        self.assertNotIn("SKIP", result.stdout)

        skipped = self.make("-n", ".example-server-build", "GEAR=toolkit-db", "EXAMPLE_SERVER_ALL_FEATURES=file-parser")
        self.assertEqual(skipped.returncode, 0, skipped.stdout + skipped.stderr)
        self.assertIn("SKIP: GEAR=toolkit-db", skipped.stdout)

    def test_openapi_waits_for_readiness_before_fetching_the_document(self):
        for gear in ("", "file-parser"):
            with self.subTest(gear=gear):
                result = self.make(
                    "-n", "-o", "py-env", "-o", ".example-server-build",
                    "openapi", f"GEAR={gear}",
                    "EXAMPLE_SERVER_ALL_FEATURES=file-parser",
                    "OPENAPI_URL=http://127.0.0.1:18087/cf/openapi.json",
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                wait = 'while ! curl -fsS "http://127.0.0.1:18087/cf/readyz"'
                fetch = 'curl -fsS "http://127.0.0.1:18087/cf/openapi.json" -o'
                self.assertIn(wait, result.stdout)
                self.assertIn(fetch, result.stdout)
                self.assertLess(result.stdout.index(wait), result.stdout.index(fetch))


# Paths and names that exist only in gears-rust.
REPOSITORY_ONLY = ("apps/", "testing/", "tools/", "example-server", "toolkit", "mini-chat", "PY_ENV", "$(PYTHON)")


class LibraryContentTests(unittest.TestCase):
    def test_driver_only_includes_the_two_files(self):
        lines = [line for line in (ROOT / "Makefile").read_text(encoding="utf-8").splitlines()
                 if line.strip() and not line.startswith("#")]
        self.assertEqual(lines, [".DEFAULT_GOAL := help", "include gears-rust.mk", "include .gears-dna/gears.mk"])

    def test_library_is_one_versioned_file(self):
        text = GEARS_MK.read_text(encoding="utf-8")
        self.assertIsNone(re.search(r"^\s*-?s?include\b", text, re.MULTILINE))
        header = re.search(r"^# Version: (\S+)$", text, re.MULTILINE)
        variable = re.search(r"^GEARS_MK_VERSION := (\S+)$", text, re.MULTILINE)
        self.assertIsNotNone(header)
        self.assertIsNotNone(variable)
        self.assertEqual(header.group(1), variable.group(1))

    def test_library_has_no_repository_specific_commands(self):
        for number, line in enumerate(GEARS_MK.read_text(encoding="utf-8").splitlines(), 1):
            if line.lstrip().startswith("#"):
                continue
            for word in REPOSITORY_ONLY:
                self.assertNotIn(word, line, f"gears.mk:{number}")


CONSUMER_DRIVER = """.DEFAULT_GOAL := help

include my-gear.mk
include .gears-dna/gears.mk
"""

CONSUMER_LOCAL = """CLIPPY_HACK_CRATES := -p my-gear

ci: project-integration

# Run tests with the integration feature.
project-integration:
\tcargo nextest run -p my-gear --features integration

# Run one nextest lane with a JUnit report.
project-lane:
\t$(call nextest_run,my-lane,-p my-gear)
"""


@unittest.skipUnless(MAKE, "GNU Make is required")
class LibraryConsumerTests(unittest.TestCase):
    """A Gear project outside this repository: a driver, its own make file and a copy of gears.mk."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="gears make consumer ")
        self.addCleanup(self.temp.cleanup)
        self.project = Path(self.temp.name)
        (self.project / ".gears-dna").mkdir()
        shutil.copyfile(GEARS_MK, self.project / ".gears-dna" / "gears.mk")
        (self.project / "Makefile").write_text(CONSUMER_DRIVER, encoding="utf-8")
        (self.project / "my-gear.mk").write_text(CONSUMER_LOCAL, encoding="utf-8")

    def make(self, *arguments, env=None):
        return subprocess.run([MAKE, "--no-print-directory", 'PYTHON_BOOTSTRAP="' + Path(sys.executable).as_posix() + '"',
                               *arguments], cwd=self.project, env=clean_env() if env is None else env, text=True, encoding="utf-8", errors="replace",
                              capture_output=True)

    def test_preinstalled_tools_checks_each_executable_without_installing(self):
        bin_dir = self.project / "bin"
        bin_dir.mkdir()
        suffix = ".exe" if os.name == "nt" else ""
        for tool in ("fixture-first", "fixture-second"):
            executable = bin_dir / f"cargo-{tool}{suffix}"
            shutil.copyfile(sys.executable, executable)
            executable.chmod(0o755)
        env = clean_env()
        env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
        present = self.make("install-tools", "CI_PREINSTALLED_TOOLS=fixture-first fixture-second", env=env)
        self.assertEqual(present.returncode, 0, present.stdout + present.stderr)
        self.assertNotIn("Installing", present.stdout)
        for tools in ("fixture-missing fixture-second", "fixture-first fixture-missing"):
            with self.subTest(tools=tools):
                missing = self.make("install-tools", f"CI_PREINSTALLED_TOOLS={tools}", env=env)
                self.assertNotEqual(missing.returncode, 0, missing.stdout + missing.stderr)
                self.assertIn("cargo-fixture-missing is not installed", missing.stdout + missing.stderr)

    def test_help_lists_library_and_project_targets(self):
        result = self.make("help")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for target in ("fmt", "clippy", "test", "deny", "ci", "project-integration"):
            self.assertIn(f" {target} ", result.stdout)
        for target in ("test-integration", "e2e-local", "openapi", "make build", "make all"):
            self.assertNotIn(target, result.stdout)
        # The project's own targets have no library section.
        self.assertIn("Other targets:", result.stdout)
        # Only the library's parameters, and only its targets.
        self.assertIn("GEAR=<gear>", result.stdout)
        for text in ("LANE=", "PRESET=", "build dist run"):
            self.assertNotIn(text, result.stdout)

    def test_target_help_works_in_the_project(self):
        result = self.make("help-test")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for text in ("make test", "defined in .gears-dna/gears.mk", "GEAR=<gear>", "GEAR_TEST_ARGS"):
            self.assertIn(text, result.stdout)

    def test_ci_runs_library_checks_for_the_project_only(self):
        result = self.make("-n", "ci")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for command in ("cargo fmt --all --check", "cargo clippy --workspace",
                        "cargo hack clippy -p my-gear", "cargo nextest run --workspace", "cargo deny check",
                        "cargo gears lint", "cargo nextest run -p my-gear --features integration"):
            self.assertIn(command, result.stdout)
        for word in REPOSITORY_ONLY + ("cf-gears-",):
            self.assertNotIn(word, result.stdout)

    @unittest.skipIf(os.name == "nt", "uses a POSIX cargo stub")
    def test_scoped_test_requires_packages_before_running_nextest(self):
        cargo = self.project / "cargo"
        cargo.write_text("""#!/bin/sh
case "$*" in
    "gears ls packages "*--include-rdeps*) echo "$PACKAGES" ;;
    "nextest run "*) echo "$*" > nextest.args ;;
    *) exit 2 ;;
esac
""", encoding="utf-8")
        cargo.chmod(0o755)
        (self.project / "cargo-nextest").symlink_to(cargo)
        env = clean_env()
        env["PATH"] = str(self.project) + os.pathsep + env.get("PATH", "")
        args = self.project / "nextest.args"

        env["PACKAGES"] = ""
        missing = self.make("test", "GEAR=missing", "CI_PREINSTALLED_TOOLS=nextest", env=env)
        self.assertNotEqual(missing.returncode, 0, missing.stdout + missing.stderr)
        self.assertIn("GEAR=missing: no package", missing.stderr)
        self.assertFalse(args.exists())

        env["PACKAGES"] = "-p my-gear -p dependent"
        found = self.make("test", "GEAR=my-gear", "CI_PREINSTALLED_TOOLS=nextest", env=env)
        self.assertEqual(found.returncode, 0, found.stdout + found.stderr)
        self.assertIn("nextest run -p my-gear -p dependent", args.read_text(encoding="utf-8"))

    def test_nextest_run_saves_reports_without_an_enrich_script(self):
        result = self.make("-n", "project-lane", "JUNIT_DIR=reports")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('cp "$junit" "reports/my-lane.xml"', result.stdout)
        self.assertNotIn("python3", result.stdout)

    def test_security_skips_fips_policy_without_its_config(self):
        result = self.make("-n", "security")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("cargo deny check", result.stdout)
        self.assertNotIn("deny-fips.toml", result.stdout)

    def test_clippy_skips_cargo_hack_without_crates(self):
        result = self.make("-n", "clippy", "CLIPPY_HACK_CRATES=")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("cargo clippy --workspace", result.stdout)
        self.assertNotIn("cargo hack", result.stdout)
        self.assertNotIn("cargo-hack", result.stdout)

    def run_clippy(self, log_name, *arguments, target="clippy", cargo_status=0):
        """Run a clippy recipe with stub tools; return the result and the cargo calls, one per line."""
        bin_dir = self.project / "bin"
        bin_dir.mkdir(exist_ok=True)
        stubs = {"cargo": f'echo "$*" >> "$CARGO_LOG"\nexit {cargo_status}', "cargo-hack": "exit 0",
                 "rustup": "echo clippy"}
        for name, body in stubs.items():
            stub = bin_dir / name
            stub.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
            stub.chmod(0o755)
        log = self.project / log_name
        env = clean_env()
        env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
        env["CARGO_LOG"] = str(log)
        result = self.make(target, *arguments, env=env)
        return result, log.read_text(encoding="utf-8").splitlines() if log.exists() else []

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_runs_the_feature_pass_on_the_selected_packages(self):
        result, calls = self.run_clippy("cargo.log", "CLIPPY_HACK_SELECT=echo -p one -p two")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, [
            "clippy --workspace --all-targets --all-features -- -D warnings -D clippy::perf",
            "hack clippy -p one -p two --all-targets --each-feature -- -D warnings -D clippy::perf",
        ])

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_skips_the_feature_pass_when_no_package_is_selected(self):
        result, calls = self.run_clippy("cargo.log", "CLIPPY_HACK_SELECT=true")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, ["clippy --workspace --all-targets --all-features -- -D warnings -D clippy::perf"])
        self.assertIn("clippy: no package selected for the per-feature pass", result.stdout.splitlines())

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_fails_when_the_package_selection_fails(self):
        (self.project / "fail.sh").write_text('echo "-p one"\nexit 3\n', encoding="utf-8")
        result, calls = self.run_clippy("cargo.log", "CLIPPY_HACK_SELECT=sh fail.sh")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, ["clippy --workspace --all-targets --all-features -- -D warnings -D clippy::perf"])

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_gear_scoped_clippy_runs_the_feature_pass_on_the_gears_packages(self):
        # fail.sh makes the run fail if a GEAR= run executes the selection command.
        (self.project / "fail.sh").write_text('echo "-p one"\nexit 3\n', encoding="utf-8")
        settings = {
            "crates": [],
            "select": ["CLIPPY_HACK_CRATES=", "CLIPPY_HACK_SELECT=sh fail.sh"],
        }
        for name, arguments in settings.items():
            with self.subTest(setting=name):
                result, calls = self.run_clippy(f"{name}.log", "GEAR=g", "GEAR_PKGS=-p g -p g-sdk", *arguments)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(calls, [
                    "clippy -p g -p g-sdk --all-targets --all-features -- -D warnings",
                    "hack clippy -p g -p g-sdk --all-targets --each-feature -- -D warnings -D clippy::perf",
                ])

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_gear_scoped_clippy_skips_the_feature_pass_when_none_is_configured(self):
        result, calls = self.run_clippy("cargo.log", "GEAR=g", "GEAR_PKGS=-p g -p g-sdk", "CLIPPY_HACK_CRATES=")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, ["clippy -p g -p g-sdk --all-targets --all-features -- -D warnings"])

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_features_runs_only_the_feature_pass_and_keeps_going(self):
        result, calls = self.run_clippy("cargo.log", "CLIPPY_HACK_SELECT=echo -p one -p two",
                                        target="clippy-features")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, [
            "hack clippy -p one -p two --all-targets --each-feature --keep-going -- -D warnings -D clippy::perf",
        ])
        self.assertEqual(result.stdout.splitlines()[-1], "clippy: per-feature pass finished")

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_features_passes_extra_options_before_the_lints(self):
        result, calls = self.run_clippy("cargo.log", "CLIPPY_HACK_EXCLUDE=--exclude-features x",
                                        "CLIPPY_HACK_ARGS=--partition 2/3", target="clippy-features")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, [
            "hack clippy -p my-gear --all-targets --each-feature --keep-going --exclude-features x "
            "--partition 2/3 -- -D warnings -D clippy::perf",
        ])

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_features_covers_the_gears_packages_with_gear(self):
        # fail.sh makes the run fail if a GEAR= run executes the selection command.
        (self.project / "fail.sh").write_text('echo "-p one"\nexit 3\n', encoding="utf-8")
        settings = {
            "select": ["CLIPPY_HACK_SELECT=sh fail.sh"],
            "empty": ["CLIPPY_HACK_CRATES=", "CLIPPY_HACK_SELECT="],
        }
        for name, arguments in settings.items():
            with self.subTest(setting=name):
                result, calls = self.run_clippy(f"{name}.log", "GEAR=g", "GEAR_PKGS=-p g -p g-sdk", *arguments,
                                                target="clippy-features")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(calls, [
                    "hack clippy -p g -p g-sdk --all-targets --each-feature --keep-going "
                    "-- -D warnings -D clippy::perf",
                ])

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_features_skips_when_no_package_is_selected(self):
        settings = {
            "select": ["CLIPPY_HACK_SELECT=true"],
            "empty": ["CLIPPY_HACK_CRATES=", "CLIPPY_HACK_SELECT="],
        }
        for name, arguments in settings.items():
            with self.subTest(setting=name):
                result, calls = self.run_clippy(f"{name}.log", *arguments, target="clippy-features")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(calls, [])
                self.assertIn("clippy: no package selected for the per-feature pass", result.stdout.splitlines())
                self.assertNotIn("clippy: per-feature pass finished", result.stdout.splitlines())

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_features_fails_when_the_package_selection_fails(self):
        (self.project / "fail.sh").write_text('echo "-p one"\nexit 3\n', encoding="utf-8")
        result, calls = self.run_clippy("cargo.log", "CLIPPY_HACK_SELECT=sh fail.sh", target="clippy-features")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("make clippy-features", result.stdout)  # the recipe ran up to the selection
        self.assertEqual(calls, [])
        self.assertNotIn("clippy: per-feature pass finished", result.stdout.splitlines())

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_features_fails_without_the_closing_line_when_a_command_fails(self):
        result, calls = self.run_clippy("cargo.log", target="clippy-features", cargo_status=1)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, [
            "hack clippy -p my-gear --all-targets --each-feature --keep-going -- -D warnings -D clippy::perf",
        ])
        self.assertNotIn("clippy: per-feature pass finished", result.stdout.splitlines())

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_ignores_the_options_of_clippy_features(self):
        result, calls = self.run_clippy("cargo.log", "CLIPPY_HACK_ARGS=--partition 1/2")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, [
            "clippy --workspace --all-targets --all-features -- -D warnings -D clippy::perf",
            "hack clippy -p my-gear --all-targets --each-feature -- -D warnings -D clippy::perf",
        ])

    @unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
    def test_clippy_features_on_the_workspace_runs_the_command_of_clippy_deep(self):
        command = ("hack clippy --workspace --all-targets --each-feature --keep-going --exclude-features x "
                   "-- -D warnings -D clippy::perf")
        result, calls = self.run_clippy("features.log", "CLIPPY_HACK_EXCLUDE=--exclude-features x",
                                        "CLIPPY_HACK_SELECT=", "CLIPPY_HACK_CRATES=--workspace",
                                        target="clippy-features")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, [command])
        result, calls = self.run_clippy("deep.log", "CLIPPY_HACK_EXCLUDE=--exclude-features x", target="clippy-deep")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, [command])

    def test_clippy_deep_continues_after_a_failing_crate_or_feature(self):
        result = self.make("-n", "clippy-deep")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        commands = [line.split() for line in result.stdout.splitlines() if line.startswith("cargo hack")]
        self.assertEqual(commands, [[
            "cargo", "hack", "clippy", "--workspace", "--all-targets", "--each-feature", "--keep-going",
            "--", "-D", "warnings", "-D", "clippy::perf",
        ]])


if __name__ == "__main__":
    unittest.main()
