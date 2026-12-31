#!/usr/bin/env python3
"""Validate the isolated swirld presentation-latency benchmark trace.

The default contract is one unmeasured primer followed by exactly 200 measured
cycles.  Every cycle must be correlated by ``invocation_id`` and ordered as::

    press -> first_frame -> cancel -> overlay_hidden

``cancel`` is the safe benchmark terminal: it cannot execute an action if the
pointer moves.  Normal release traces remain available with ``--terminal
release``; terminal kinds may never be mixed in one trace.

The primer establishes the compositor presentation clock and is excluded from
all metrics.  It may therefore be cold with ``latency_ns=unknown`` and
``metric_status=primer_clock_unavailable``.  Every measured first frame must
instead have ``class=warm``, an integer ``latency_ns``,
``metric_status=valid``, and ``sync_output=true``.  Legacy microsecond or
millisecond fields are never accepted as gating evidence.

Optional pointer-to-highlight samples use a direct ``latency_ns`` on a
``highlight`` event or paired ``timestamp_ns`` values.  Every completed cycle
requires ``overlay_hidden source=wp_presentation hidden_kind=presentation
metric_status=valid sync_output=true latency_ns=<integer>``; server
acknowledgment is not evidence that pixels stopped being visible.

Percentiles use nearest rank.  For 200 values, p95 is sorted zero-based index
189.  Exit status 0 means the trace is valid and the gate passed, 1 means the
50,000,000 ns gate failed, and 2 means the trace or command line was invalid.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterable, Sequence, TextIO


DEFAULT_EXPECTED_RUNS = 200
DEFAULT_ACTIVATION_P95_NS = 50_000_000
EXIT_GATE_FAILED = 1
EXIT_INVALID_TRACE = 2

TERMINALS = ("cancel", "release")
POINTER_EVENTS = frozenset(("pointer", "pointer_motion"))
HIGHLIGHT_EVENTS = frozenset(
    ("highlight", "highlight_changed", "selection_changed")
)
UNSUCCESSFUL_EVENTS = frozenset(
    (
        "cancelled",
        "overlay_closed",
        "pointer_focus_lost",
        "secondary_button",
    )
)
TIMESTAMP_FIELDS = ("timestamp_ns", "ts_ns", "monotonic_ns")

# Rust Debug values may contain punctuation. Quoted values with spaces remain a
# single field, while arbitrary journald prefixes are ignored.
FIELD_RE = re.compile(
    r"(?<!\S)([A-Za-z_][A-Za-z0-9_.-]*)=(\"(?:\\.|[^\"])*\"|'(?:\\.|[^'])*'|\S+)"
)


class TraceValidationError(Exception):
    """A trace cannot prove the requested presentation-latency gate."""

    def __init__(self, errors: Sequence[str]) -> None:
        super().__init__(errors[0] if errors else "invalid trace")
        self.errors = list(errors)


@dataclass(frozen=True)
class LogEvent:
    """One parsed logfmt event and its source location."""

    name: str
    invocation_id: int | None
    fields: dict[str, str]
    line_number: int
    sequence: int


@dataclass
class Invocation:
    """All events sharing one invocation ID."""

    invocation_id: int
    events: list[LogEvent] = field(default_factory=list)

    def named(self, name: str) -> list[LogEvent]:
        return [event for event in self.events if event.name == name]


@dataclass(frozen=True)
class MetricSummary:
    """Nearest-rank nanosecond summary for one metric."""

    samples: int
    p50_ns: int
    p95_ns: int
    max_ns: int


@dataclass(frozen=True)
class Analysis:
    """Validated benchmark runs and metrics exposed by the trace."""

    expected_runs: int
    observed_runs: int
    primer_invocation_id: int
    terminal: str
    metrics: dict[str, MetricSummary | None]
    activation_p95_limit_ns: int

    @property
    def activation_passed(self) -> bool:
        activation = self.metrics["warm_activation_ns"]
        assert activation is not None
        return activation.p95_ns <= self.activation_p95_limit_ns


def _unquote(value: str) -> str:
    if len(value) >= 2 and value[0] == value[-1] and value[0] in ("'", '"'):
        return value[1:-1]
    return value


def parse_events(lines: Iterable[str]) -> tuple[list[LogEvent], list[str]]:
    """Parse event-bearing lines and collect malformed correlation errors."""

    events: list[LogEvent] = []
    errors: list[str] = []
    for line_number, line in enumerate(lines, start=1):
        fields = {
            match.group(1): _unquote(match.group(2))
            for match in FIELD_RE.finditer(line)
        }
        name = fields.get("event")
        if name is None:
            continue

        raw_invocation_id = fields.get("invocation_id")
        invocation_id: int | None = None
        if raw_invocation_id is not None:
            try:
                invocation_id = int(raw_invocation_id, 10)
                if invocation_id <= 0:
                    raise ValueError
            except ValueError:
                errors.append(
                    f"line {line_number}: invocation_id must be a positive integer"
                )
                continue
        elif _requires_invocation_id(name):
            errors.append(f"line {line_number}: event={name} has no invocation_id")

        events.append(
            LogEvent(
                name=name,
                invocation_id=invocation_id,
                fields=fields,
                line_number=line_number,
                sequence=len(events),
            )
        )
    return events, errors


def _requires_invocation_id(event_name: str) -> bool:
    return (
        event_name in ("press", "first_frame", "overlay_hidden", *TERMINALS)
        or event_name in POINTER_EVENTS
        or event_name in HIGHLIGHT_EVENTS
        or event_name in UNSUCCESSFUL_EVENTS
        or event_name.endswith("_failed")
    )


def analyze(
    lines: Iterable[str],
    *,
    expected_runs: int = DEFAULT_EXPECTED_RUNS,
    terminal: str = "cancel",
    activation_p95_limit_ns: int = DEFAULT_ACTIVATION_P95_NS,
) -> Analysis:
    """Validate a primer plus *expected_runs* and calculate gate metrics."""

    if expected_runs <= 0:
        raise ValueError("expected_runs must be positive")
    if terminal not in TERMINALS:
        raise ValueError(f"terminal must be one of {TERMINALS}")
    if activation_p95_limit_ns < 0:
        raise ValueError("activation_p95_limit_ns must be non-negative")

    events, errors = parse_events(lines)
    ready_events = [event for event in events if event.name == "daemon_ready"]
    if len(ready_events) != 1:
        errors.append(
            f"trace requires exactly one event=daemon_ready, found {len(ready_events)}; "
            "a single daemon instance must be proven"
        )

    invocations: dict[int, Invocation] = {}
    for event in events:
        if event.invocation_id is None:
            if event.name == "activation_failed" or event.name.endswith("_failed"):
                errors.append(
                    f"line {event.line_number}: uncorrelated failure event={event.name}"
                )
            continue
        invocation = invocations.setdefault(
            event.invocation_id, Invocation(event.invocation_id)
        )
        invocation.events.append(event)

    ordered: list[Invocation] = []
    for invocation in invocations.values():
        errors.extend(_validate_lifecycle(invocation, terminal))
        presses = invocation.named("press")
        if presses:
            ordered.append(invocation)
    ordered.sort(key=lambda invocation: invocation.named("press")[0].sequence)

    required_total = expected_runs + 1
    if len(ordered) != required_total:
        errors.append(
            f"expected exactly 1 primer + {expected_runs} measured runs "
            f"({required_total} total), found {len(ordered)}"
        )

    primer = ordered[0] if ordered else None
    measured = ordered[1:]
    if primer is not None:
        errors.extend(_validate_primer(primer))

    activation_samples: list[int] = []
    pointer_highlight_samples: list[int] = []
    hide_samples: list[int] = []
    for invocation in measured:
        first_frames = invocation.named("first_frame")
        if len(first_frames) == 1:
            latency = _validate_measured_first_frame(first_frames[0], errors)
            if latency is not None:
                activation_samples.append(latency)

        pointer_highlight_samples.extend(
            _pointer_highlight_durations(invocation, errors)
        )
        hidden = invocation.named("overlay_hidden")
        if len(hidden) == 1:
            hide_latency = _required_latency_ns(
                hidden[0], errors, context="measured presentation hide"
            )
            if hide_latency is not None:
                hide_samples.append(hide_latency)

    if len(activation_samples) != expected_runs:
        errors.append(
            "valid latency_ns is required for every measured warm first frame "
            f"({len(activation_samples)}/{expected_runs} samples present)"
        )
    if len(hide_samples) != expected_runs:
        errors.append(
            "valid presentation hide latency_ns is required for every measured "
            f"invocation ({len(hide_samples)}/{expected_runs} samples present)"
        )

    if errors:
        raise TraceValidationError(_deduplicate(errors))

    terminal_metric = f"{terminal}_to_hide_ns"
    return Analysis(
        expected_runs=expected_runs,
        observed_runs=len(measured),
        primer_invocation_id=primer.invocation_id,
        terminal=terminal,
        metrics={
            "warm_activation_ns": summarize(activation_samples),
            "pointer_to_highlight_ns": summarize(pointer_highlight_samples),
            terminal_metric: summarize(hide_samples),
        },
        activation_p95_limit_ns=activation_p95_limit_ns,
    )


def _validate_lifecycle(invocation: Invocation, terminal: str) -> list[str]:
    errors: list[str] = []
    required = ("press", "first_frame", terminal, "overlay_hidden")
    event_by_name: dict[str, LogEvent] = {}
    for name in required:
        matches = invocation.named(name)
        if len(matches) != 1:
            errors.append(
                f"invocation {invocation.invocation_id}: expected exactly one "
                f"event={name}, found {len(matches)}"
            )
        else:
            event_by_name[name] = matches[0]

    other_terminal = "release" if terminal == "cancel" else "cancel"
    other_count = len(invocation.named(other_terminal))
    if other_count:
        errors.append(
            f"invocation {invocation.invocation_id}: mixed lifecycle contains "
            f"{other_count} event={other_terminal}; expected event={terminal} only"
        )

    if len(event_by_name) == len(required):
        sequence = [event_by_name[name].sequence for name in required]
        if sequence != sorted(sequence):
            errors.append(
                f"invocation {invocation.invocation_id}: lifecycle is out of order; "
                f"expected press -> first_frame -> {terminal} -> overlay_hidden"
            )

    hidden = invocation.named("overlay_hidden")
    if len(hidden) == 1:
        hidden_event = hidden[0]
        if hidden_event.fields.get("hidden_kind") != "presentation":
            observed = hidden_event.fields.get("hidden_kind", "missing")
            errors.append(
                f"invocation {invocation.invocation_id}: overlay_hidden requires "
                f"hidden_kind=presentation, found {observed}"
            )
        for field_name, required_value in (
            ("source", "wp_presentation"),
            ("metric_status", "valid"),
            ("sync_output", "true"),
        ):
            if hidden_event.fields.get(field_name) != required_value:
                errors.append(
                    f"invocation {invocation.invocation_id}: overlay_hidden requires "
                    f"{field_name}={required_value}"
                )

    terminal_events = invocation.named(terminal)
    if terminal == "cancel" and len(terminal_events) == 1:
        reason = terminal_events[0].fields.get("reason", "missing")
        if reason != "ShortcutBackend":
            errors.append(
                f"invocation {invocation.invocation_id}: benchmark cancel requires "
                f"reason=ShortcutBackend, found {reason}"
            )

    for event in invocation.events:
        if event.name.endswith("_failed") or event.name in UNSUCCESSFUL_EVENTS:
            errors.append(
                f"invocation {invocation.invocation_id}: unsuccessful "
                f"event={event.name} on line {event.line_number}"
            )
        if terminal == "cancel" and event.name in ("action_started", "action_finished"):
            errors.append(
                f"invocation {invocation.invocation_id}: cancel-only benchmark "
                f"must not emit event={event.name}"
            )
        if event.name == "action_finished" and event.fields.get("outcome") not in (
            None,
            "success",
        ):
            errors.append(
                f"invocation {invocation.invocation_id}: action outcome is "
                f"{event.fields['outcome']} on line {event.line_number}"
            )
    return errors


def _validate_primer(invocation: Invocation) -> list[str]:
    """Allow a clock-establishing cold/unknown primer without gating on it."""

    errors: list[str] = []
    first_frames = invocation.named("first_frame")
    if len(first_frames) != 1:
        return errors
    event = first_frames[0]
    if event.fields.get("source") != "wp_presentation":
        errors.append(
            f"primer invocation {invocation.invocation_id}: first_frame requires "
            "source=wp_presentation"
        )
    if event.fields.get("sync_output") != "true":
        errors.append(
            f"primer invocation {invocation.invocation_id}: first_frame requires "
            "sync_output=true"
        )
    class_name = event.fields.get("class")
    if class_name not in ("cold", "warm"):
        errors.append(
            f"primer invocation {invocation.invocation_id}: class must be cold or warm"
        )
    raw_latency = event.fields.get("latency_ns")
    status = event.fields.get("metric_status")
    if raw_latency == "unknown":
        if status != "primer_clock_unavailable":
            errors.append(
                f"primer invocation {invocation.invocation_id}: unknown latency_ns "
                "requires metric_status=primer_clock_unavailable"
            )
    elif raw_latency is None:
        errors.append(
            f"primer invocation {invocation.invocation_id}: missing latency_ns"
        )
    else:
        _parse_non_negative_ns(event, "latency_ns", errors)
        if status != "valid":
            errors.append(
                f"primer invocation {invocation.invocation_id}: numeric latency_ns "
                "requires metric_status=valid"
            )
    hidden = invocation.named("overlay_hidden")
    if len(hidden) == 1:
        _required_latency_ns(hidden[0], errors, context="primer presentation hide")
    return errors


def _validate_measured_first_frame(
    event: LogEvent, errors: list[str]
) -> int | None:
    invocation_id = event.invocation_id
    if event.fields.get("source") != "wp_presentation":
        errors.append(
            f"invocation {invocation_id}: measured first_frame requires "
            "source=wp_presentation"
        )
    if event.fields.get("class") != "warm":
        errors.append(
            f"invocation {invocation_id}: measured first_frame requires class=warm"
        )
    if event.fields.get("metric_status") != "valid":
        errors.append(
            f"invocation {invocation_id}: measured first_frame requires "
            "metric_status=valid"
        )
    if event.fields.get("sync_output") != "true":
        errors.append(
            f"invocation {invocation_id}: measured first_frame requires sync_output=true"
        )

    if "latency_ns" not in event.fields:
        legacy_fields = [
            name for name in ("latency_us", "latency_ms") if name in event.fields
        ]
        if legacy_fields:
            errors.append(
                f"invocation {invocation_id}: {', '.join(legacy_fields)} is "
                "non-gating legacy data; latency_ns is required"
            )
        else:
            errors.append(
                f"invocation {invocation_id}: measured first_frame is missing latency_ns"
            )
        return None
    return _parse_non_negative_ns(event, "latency_ns", errors)


def _required_latency_ns(
    event: LogEvent, errors: list[str], *, context: str
) -> int | None:
    raw = event.fields.get("latency_ns")
    if raw is None:
        errors.append(
            f"invocation {event.invocation_id}: {context} is missing latency_ns"
        )
        return None
    if raw == "unknown":
        errors.append(
            f"invocation {event.invocation_id}: {context} requires numeric latency_ns"
        )
        return None
    return _parse_non_negative_ns(event, "latency_ns", errors)


def _pointer_highlight_durations(
    invocation: Invocation, errors: list[str]
) -> list[int]:
    samples: list[int] = []
    pending_pointer: LogEvent | None = None
    for event in invocation.events:
        if event.name in POINTER_EVENTS:
            pending_pointer = event
            continue
        if event.name not in HIGHLIGHT_EVENTS:
            continue

        if "latency_ns" in event.fields:
            latency = _parse_non_negative_ns(event, "latency_ns", errors)
            if latency is not None:
                samples.append(latency)
            pending_pointer = None
            continue
        if pending_pointer is None:
            continue

        pointer_timestamp = _optional_timestamp_ns(pending_pointer, errors)
        highlight_timestamp = _optional_timestamp_ns(event, errors)
        if pointer_timestamp is not None and highlight_timestamp is not None:
            if highlight_timestamp < pointer_timestamp:
                errors.append(
                    f"invocation {invocation.invocation_id}: highlight timestamp "
                    "precedes its pointer event"
                )
            else:
                samples.append(highlight_timestamp - pointer_timestamp)
        elif (pointer_timestamp is None) != (highlight_timestamp is None):
            errors.append(
                f"invocation {invocation.invocation_id}: incomplete nanosecond "
                "timestamps for pointer -> highlight"
            )
        pending_pointer = None
    return samples


def _optional_timestamp_ns(event: LogEvent, errors: list[str]) -> int | None:
    for name in TIMESTAMP_FIELDS:
        if name in event.fields:
            return _parse_non_negative_ns(event, name, errors)
    return None


def _parse_non_negative_ns(
    event: LogEvent, field_name: str, errors: list[str]
) -> int | None:
    raw = event.fields.get(field_name)
    assert raw is not None
    try:
        value = int(raw, 10)
    except ValueError:
        errors.append(
            f"line {event.line_number}: {field_name} must be a non-negative integer"
        )
        return None
    if value < 0:
        errors.append(
            f"line {event.line_number}: {field_name} must be a non-negative integer"
        )
        return None
    return value


def summarize(samples: Sequence[int]) -> MetricSummary | None:
    """Summarize nanoseconds with deterministic nearest-rank percentiles."""

    if not samples:
        return None
    ordered = sorted(samples)
    return MetricSummary(
        samples=len(ordered),
        p50_ns=_nearest_rank(ordered, 0.50),
        p95_ns=_nearest_rank(ordered, 0.95),
        max_ns=ordered[-1],
    )


def _nearest_rank(ordered: Sequence[int], quantile: float) -> int:
    rank = max(1, math.ceil(quantile * len(ordered)))
    return ordered[rank - 1]


def _deduplicate(errors: Sequence[str]) -> list[str]:
    return list(dict.fromkeys(errors))


def _analysis_as_json(analysis: Analysis) -> dict[str, object]:
    metrics: dict[str, object] = {}
    for name, summary in analysis.metrics.items():
        if summary is None:
            metrics[name] = None
            continue
        value: dict[str, object] = {
            "samples": summary.samples,
            "p50_ns": summary.p50_ns,
            "p95_ns": summary.p95_ns,
            "max_ns": summary.max_ns,
        }
        if name == "warm_activation_ns":
            value["p95_limit_ns"] = analysis.activation_p95_limit_ns
            value["gate"] = "pass" if analysis.activation_passed else "fail"
        metrics[name] = value
    return {
        "status": "pass" if analysis.activation_passed else "fail",
        "runs": {
            "primer": 1,
            "primer_invocation_id": analysis.primer_invocation_id,
            "expected": analysis.expected_runs,
            "observed": analysis.observed_runs,
            "terminal": analysis.terminal,
        },
        "metrics": metrics,
    }


def _ns_as_ms(value: int) -> str:
    return f"{value / 1_000_000:.3f}"


def print_text_report(analysis: Analysis, output: TextIO = sys.stdout) -> None:
    """Render a compact human-readable gate report."""

    print(
        f"runs: primer=1 measured={analysis.observed_runs}/{analysis.expected_runs} "
        f"terminal={analysis.terminal}",
        file=output,
    )
    print(
        "metric                     samples       p50 ns       p95 ns       max ns   p95 ms   gate",
        file=output,
    )
    terminal_metric = f"{analysis.terminal}_to_hide_ns"
    for name in (
        "warm_activation_ns",
        "pointer_to_highlight_ns",
        terminal_metric,
    ):
        summary = analysis.metrics[name]
        label = name.removesuffix("_ns")
        if summary is None:
            print(
                f"{label:<26} {'n/a':>7} {'n/a':>12} {'n/a':>12} "
                f"{'n/a':>12} {'n/a':>8}   not recorded",
                file=output,
            )
            continue
        gate = "observed"
        if name == "warm_activation_ns":
            gate = (
                f"PASS <= {_ns_as_ms(analysis.activation_p95_limit_ns)} ms"
                if analysis.activation_passed
                else f"FAIL > {_ns_as_ms(analysis.activation_p95_limit_ns)} ms"
            )
        print(
            f"{label:<26} {summary.samples:>7} {summary.p50_ns:>12} "
            f"{summary.p95_ns:>12} {summary.max_ns:>12} "
            f"{_ns_as_ms(summary.p95_ns):>8}   {gate}",
            file=output,
        )


def _positive_int(value: str) -> int:
    parsed = int(value)
    if parsed <= 0:
        raise argparse.ArgumentTypeError("must be a positive integer")
    return parsed


def _non_negative_int(value: str) -> int:
    parsed = int(value)
    if parsed < 0:
        raise argparse.ArgumentTypeError("must be non-negative")
    return parsed


def build_argument_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "Validate one swirld clock primer plus warm presentation runs and "
            "enforce the activation p95 gate."
        )
    )
    parser.add_argument(
        "trace",
        nargs="?",
        default="-",
        help="log file to analyze, or - for stdin (default: stdin)",
    )
    parser.add_argument(
        "--expected-runs",
        type=_positive_int,
        default=DEFAULT_EXPECTED_RUNS,
        help=f"required measured invocation count (default: {DEFAULT_EXPECTED_RUNS})",
    )
    parser.add_argument(
        "--terminal",
        choices=TERMINALS,
        default="cancel",
        help="required terminal event for every cycle (default: cancel)",
    )
    parser.add_argument(
        "--activation-p95-ns",
        type=_non_negative_int,
        default=DEFAULT_ACTIVATION_P95_NS,
        help=(
            "maximum warm activation p95 in nanoseconds "
            f"(default: {DEFAULT_ACTIVATION_P95_NS})"
        ),
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="emit a machine-readable JSON report",
    )
    return parser


def _read_trace(path: str) -> list[str]:
    if path == "-":
        return sys.stdin.readlines()
    return Path(path).read_text(encoding="utf-8").splitlines(keepends=True)


def main(argv: Sequence[str] | None = None) -> int:
    args = build_argument_parser().parse_args(argv)
    try:
        lines = _read_trace(args.trace)
        analysis = analyze(
            lines,
            expected_runs=args.expected_runs,
            terminal=args.terminal,
            activation_p95_limit_ns=args.activation_p95_ns,
        )
    except OSError as error:
        print(f"latency trace error: {error}", file=sys.stderr)
        return EXIT_INVALID_TRACE
    except TraceValidationError as error:
        if args.json:
            print(json.dumps({"status": "error", "errors": error.errors}, indent=2))
        else:
            print("latency trace is invalid:", file=sys.stderr)
            for message in error.errors:
                print(f"  - {message}", file=sys.stderr)
        return EXIT_INVALID_TRACE

    if args.json:
        print(json.dumps(_analysis_as_json(analysis), indent=2, sort_keys=True))
    else:
        print_text_report(analysis)
    return 0 if analysis.activation_passed else EXIT_GATE_FAILED


if __name__ == "__main__":
    raise SystemExit(main())
