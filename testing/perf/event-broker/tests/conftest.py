import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


@pytest.fixture(autouse=True)
def realm_bootstrap(monkeypatch):
    """Stubs the post-import admin bootstrap, so a `bring_up` test scripts only its own calls;
    returns the real function for the tests that exercise it."""
    from runner import stack

    real = getattr(stack, "bootstrap_realm", None)
    monkeypatch.setattr(stack, "bootstrap_realm", lambda run_dir, env: None, raising=False)
    return real
