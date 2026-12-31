"""The tests of the in-process profile, against the out-of-process one.

A caller must not see which profile it talks to (DESIGN §3.8), so the tests are
the same ones; the fixtures of this suite point them at the edge.
"""
from ..task_engine.test_task_engine import *  # noqa: F401,F403
