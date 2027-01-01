"""The human-readable summary of a run's verdict."""

import re
from pathlib import Path


def render_summary(verdict: dict) -> str:
    lines = [
        f"# eb-perf run {verdict['run_id']}",
        "",
        f"Profile: {verdict['profile']}. Verdict: {verdict['verdict'].upper()}.",
    ]
    for phase in verdict["phases"]:
        lines += [
            "",
            f"## Phase {phase['index']}: {phase['name']} ({phase['scenario']})"
            f" - {phase['verdict'].upper()}",
            "",
            "| Check | Status | Summary |",
            "|---|---|---|",
        ]
        lines += [
            f"| {check['id']} | {check['status']} | {_cell(check['summary'])} |"
            for check in phase["checks"]
        ]
        lines += ["", _stats_line(phase["stats"])]
    return "\n".join(lines) + "\n"


def write_summary(text: str, run_dir: Path) -> None:
    (run_dir / "summary.md").write_text(text)


def _cell(text: str) -> str:
    """One Markdown table cell: line breaks become spaces, so the row stays one line."""
    return re.sub(r"\r\n|\r|\n", " ", text).replace("|", "\\|")


def _rate(events_per_s: float | None) -> str:
    return "n/a" if events_per_s is None else f"{events_per_s} events/s"


def _stats_line(stats: dict) -> str:
    latency = stats["e2e_ms"]
    if latency is None:
        latency_text = "End-to-end latency: n/a."
    else:
        latency_text = (
            f"End-to-end latency: {latency['min']} / {latency['mean']} / {latency['max']} ms"
            f" over {latency['count']} events."
        )
    return (
        f"Acked events: {stats['acked_events']}. Unknown: {stats['unknown_events']}."
        f" Rejected requests: {stats['rejected_requests']}. Late sends: {stats['late_sends']}."
        f" Delivered events: {stats['delivered_events']}."
        f" Foreign events: {stats['foreign_events']}."
        f" Publish rate: {_rate(stats['publish_events_per_s'])}."
        f" Delivery rate: {_rate(stats['delivery_events_per_s'])}. {latency_text}"
    )
