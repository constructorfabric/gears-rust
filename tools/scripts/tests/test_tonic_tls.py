"""The tonic TLS feature guard reads the resolved features of every tonic."""
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("tonic_tls", Path(__file__).parents[1] / "check_tonic_tls.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def metadata(*nodes):
    packages = [{"id": node_id, "name": name, "version": version}
                for node_id, name, version, _ in nodes]
    return {"packages": packages, "resolve": {"nodes": [
        {"id": node_id, "features": features} for node_id, _, _, features in nodes]}}


class TonicTlsGuardTests(unittest.TestCase):
    def test_transport_features_pass(self):
        clean = metadata(("t", "tonic", "0.14.9", ["channel", "codegen", "router", "server", "transport"]))
        self.assertEqual(guard.tonic_tls_errors(clean), [])

    def test_each_tls_feature_fails(self):
        for feature in ["tls-ring", "tls-aws-lc", "tls-native-roots", "tls-webpki-roots", "_tls-any", "tls"]:
            found = guard.tonic_tls_errors(metadata(("t", "tonic", "0.14.9", ["transport", feature])))
            self.assertEqual(found, [f"tonic 0.14.9: feature `{feature}` is enabled"])

    def test_every_tonic_version_is_checked(self):
        found = guard.tonic_tls_errors(metadata(
            ("a", "tonic", "0.14.9", ["transport"]),
            ("b", "tonic", "0.12.3", ["tls"]),
        ))
        self.assertEqual(found, ["tonic 0.12.3: feature `tls` is enabled"])

    def test_other_crates_with_tls_features_pass(self):
        other = metadata(("r", "reqwest", "0.12.0", ["rustls-tls", "tls-ring"]))
        self.assertEqual(guard.tonic_tls_errors(other), [])


if __name__ == "__main__":
    unittest.main()
