"""The flight-control build recipe (#4356) and which profiles the broker build can render."""

import enum
from pathlib import Path

from runner.profile import ProfileError
from runner.validate import all_shapes


def flight_control_recipe(repo_root: Path, image_tag: str) -> dict:
    """The stock flight-control image, built with the OIDC authn plugin and no static default."""
    return {
        "image": f"eb-perf/flight-control:{image_tag}",
        "build": {
            "context": repo_root.as_posix(),
            "dockerfile": "deploy/docker/flight-control.Dockerfile",
            "args": {
                "CARGO_NO_DEFAULT_FEATURES": "1",
                "CARGO_FEATURES": "oidc-authn",
                "BUILD_PROFILE": "release",
            },
        },
    }


class BrokerBuild(enum.Enum):
    # The broker server is the OOP server; the multi-process build joins once the OOP cluster roles land.
    SINGLE_PROCESS = "single-process"
    # The cluster variant is a seam only; check_build still refuses topology.mode cluster.
    CLUSTER = "cluster"


_RENDERED_BACKENDS = ("postgres", "memory")
_RENDERED_SHAPES = ("empty", "open", "flat")


def check_build(profile: dict, build: BrokerBuild) -> None:
    """Refuses a valid profile that `build` cannot render yet."""
    topology = profile["topology"]
    if topology["mode"] == "cluster":
        raise ProfileError(
            "topology.mode cluster needs the event-broker OOP cluster roles; "
            "this suite build runs the single-process broker"
        )
    if profile["run"]["target"] == "edge":
        raise ProfileError(
            "run.target edge needs flight-control's edge (#5717); use run.target direct"
        )
    backend = topology["backend"]["type"]
    if backend not in _RENDERED_BACKENDS:
        raise ProfileError(
            f"topology.backend.type {backend} is not rendered yet "
            "(#4356 step 6, backend overlays)"
        )
    engine = topology["gear_database"]["engine"]
    if engine != "postgres":
        raise ProfileError(
            f"topology.gear_database.engine {engine} is not rendered yet "
            "(#4356 step 6, backend overlays)"
        )
    for shape in all_shapes(profile):
        if shape["shape"] not in _RENDERED_SHAPES:
            raise ProfileError(
                f"events shape {shape['shape']} is not rendered yet "
                "(#4356 step 7, shape catalog)"
            )
