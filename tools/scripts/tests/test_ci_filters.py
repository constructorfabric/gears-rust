"""Regressions: the `fips` paths-filter in ci.yml and the types-registry-db lane in gears-rust.mk."""
from pathlib import Path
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


def fips_globs():
    """The `fips:` globs of the `Detect changed paths` filters block (no YAML parser in the stdlib).

    Every line of the `fips:` list must be a glob item or a comment: an unparsed line fails the test
    instead of being skipped.
    """
    lines = CI_YML.read_text(encoding="utf-8").splitlines()
    start = next(i for i, l in enumerate(lines) if l.strip() == "- name: Detect changed paths")
    block = next(i for i in range(start, len(lines)) if lines[i].strip() == "filters: |")
    key = next(i for i in range(block + 1, len(lines)) if lines[i].strip() == "fips:")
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
            raise AssertionError(f"unparsed line in the fips filter: {line!r}")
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


def matches(path):
    return any(glob_regex(glob).match(path) for glob in fips_globs())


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
                         "toolkit-contract", "toolkit-contract-macros", "rustls-provider")),
                     f"{FILE_STORAGE}/src/infra/signed_url/provider.rs",
                     f"{FILE_STORAGE}/src/infra/signed_url/signed_url_tests.rs",
                     f"{FILE_STORAGE}/src/infra/content/hash.rs",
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
        for glob in fips_globs():
            regex = glob_regex(glob)
            self.assertTrue(any(regex.match(f) for f in files), f"stale glob: {glob}")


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
