#!/usr/bin/env python3
"""Keep tonic's own TLS stack out of the build (ADR-0013).

gRPC TLS goes through the TLS-1 rustls configuration: hyper-rustls on the
client (`toolkit_http::H2TlsConnector`) and tokio-rustls on the server. A
tonic TLS feature would pull a second, unmanaged rustls setup (its own
crypto provider, roots and ALPN) and, with `_tls-any` on, makes tonic refuse
an `https` URI it has no TLS config for. This fails when any of them is
resolved with every feature of every workspace member enabled.
"""
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
FORBIDDEN = {
    "tls-ring", "tls-aws-lc", "tls-native-roots", "tls-webpki-roots", "_tls-any",
    # tonic < 0.14 names, so a downgrade cannot slip one back in.
    "tls", "tls-roots", "tls-webpki-roots-common",
}


def tonic_tls_errors(metadata):
    """`tonic <version>: <feature>` for each forbidden feature resolved."""
    names = {p["id"]: (p["name"], p["version"]) for p in metadata["packages"]}
    errors = []
    for node in (metadata.get("resolve") or {}).get("nodes", []):
        name, version = names.get(node["id"], (None, None))
        if name != "tonic":
            continue
        for feature in sorted(FORBIDDEN.intersection(node.get("features", []))):
            errors.append(f"tonic {version}: feature `{feature}` is enabled")
    return errors


def main():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--all-features", "--format-version", "1"],
        cwd=ROOT,
    ))
    errors = tonic_tls_errors(metadata)
    if errors:
        print("tonic TLS features are forbidden; gRPC TLS uses the rustls "
              "configuration of ADR-0013 (toolkit_http::H2TlsConnector, tokio-rustls):",
              file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    print("tonic TLS features: none enabled")
    return 0


if __name__ == "__main__":
    sys.exit(main())
