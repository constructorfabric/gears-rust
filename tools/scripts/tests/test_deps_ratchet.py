"""The deps ratchet counts gear-attribute list entries, not comments, strings or
other code, and holds the count at its baseline exactly."""
import contextlib
import importlib.util
import io
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("deps_ratchet", Path(__file__).parents[1] / "check_deps_ratchet.py")
ratchet = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ratchet)


class DepsRatchetTests(unittest.TestCase):
    def items(self, source):
        return [item for _, item in ratchet.entries(source)]

    def test_counts_each_entry_of_single_and_multi_line_lists(self):
        source = (
            '#[toolkit::gear(name = "a", deps = [authz_resolver, tenant_resolver])]\n'
            '#[toolkit::gear(\n    name = "b",\n    lifecycle(entry = "serve"),\n    deps = [\n        types_registry,\n    ],\n)]\n'
            '#[gear(name = "c", deps = [x])]\n'
        )
        self.assertEqual(self.items(source), ["authz_resolver", "tenant_resolver", "types_registry", "x"])

    def test_ignores_empty_lists_comments_and_strings(self):
        source = (
            '#[toolkit::gear(name = "a", deps = [])]\n'
            '// #[toolkit::gear(deps = [credstore])]\n'
            '/// #[toolkit::gear(deps = [cluster])]\n'
            '/* #[gear(deps = [x, y])] */\n'
            'const HINT: &str = "#[gear(deps = [authn_resolver, types_registry])]";\n'
            'const RAW: &str = r#"#[gear(name = "a", deps = [x])]"#;\n'
            'fn f<\'a>(x: &\'a str) -> char { \'"\' }\n'
        )
        self.assertEqual(self.items(source), [])

    def test_raw_string_is_not_counted(self):
        self.assertEqual(self.items('r#"deps = [x]"#'), [])

    def test_deps_outside_a_gear_attribute_is_not_counted(self):
        source = 'fn f() { let deps = [a]; }\nstruct S { deps: Vec<u8> }\n#[other(deps = [b])]\n'
        self.assertEqual(self.items(source), [])

    def test_after_is_not_counted(self):
        self.assertEqual(self.items('#[toolkit::gear(name = "a", after = ["tenant-resolver"])]'), [])

    def test_line_numbers_point_at_the_list(self):
        self.assertEqual(ratchet.entries('// x\n\n#[gear(deps = [a])]'), [(3, "a")])

    def run_main(self, count, baseline):
        saved = ratchet.scan, ratchet.BASELINE
        ratchet.scan = lambda root: [("f.rs", 1, "x")] * count
        ratchet.BASELINE = baseline
        try:
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
                return ratchet.main([]), err.getvalue()
        finally:
            ratchet.scan, ratchet.BASELINE = saved

    def test_main_fails_above_and_below_the_baseline(self):
        self.assertEqual(self.run_main(6, 5)[0], 1)
        self.assertEqual(self.run_main(5, 5), (0, ""))
        code, err = self.run_main(4, 5)
        self.assertEqual(code, 1)
        self.assertIn("Lower BASELINE", err)


if __name__ == "__main__":
    unittest.main()
