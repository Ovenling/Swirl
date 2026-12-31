"""Regression tests for the standalone presentation-latency analyzer."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import subprocess
import sys
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "analyze_latency.py"
FIXTURES = Path(__file__).with_name("fixtures")

SPEC = importlib.util.spec_from_file_location("analyze_latency", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
analyze_latency = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = analyze_latency
SPEC.loader.exec_module(analyze_latency)


class AnalyzeLatencyTests(unittest.TestCase):
    def test_valid_primer_and_warm_cancel_cycles_are_summarized(self) -> None:
        with (FIXTURES / "valid-benchmark.log").open(encoding="utf-8") as trace:
            result = analyze_latency.analyze(trace, expected_runs=3)

        activation = result.metrics["warm_activation_ns"]
        pointer = result.metrics["pointer_to_highlight_ns"]
        hidden = result.metrics["cancel_to_hide_ns"]
        assert activation is not None and pointer is not None and hidden is not None
        self.assertEqual(result.primer_invocation_id, 1)
        self.assertEqual(
            (activation.p50_ns, activation.p95_ns, activation.max_ns),
            (20_000_000, 30_000_000, 30_000_000),
        )
        self.assertEqual(
            (pointer.p50_ns, pointer.p95_ns, pointer.max_ns),
            (4_000_000, 5_000_000, 5_000_000),
        )
        self.assertEqual(
            (hidden.p50_ns, hidden.p95_ns, hidden.max_ns),
            (2_000_000, 3_000_000, 3_000_000),
        )
        self.assertTrue(result.activation_passed)

    def test_default_contract_uses_primer_plus_exactly_two_hundred_runs(self) -> None:
        trace = ["event=daemon_ready socket=/tmp/control.sock\n"]
        trace.extend(self._primer(1))
        for invocation_id in range(2, 202):
            # 0.1, 0.2, ..., 20.0 ms; nearest-rank p95 is sample 190 = 19 ms.
            trace.extend(self._warm_cycle(invocation_id, (invocation_id - 1) * 100_000))

        result = analyze_latency.analyze(trace)

        activation = result.metrics["warm_activation_ns"]
        assert activation is not None
        self.assertEqual(result.observed_runs, 200)
        self.assertEqual(activation.p95_ns, 19_000_000)
        self.assertTrue(result.activation_passed)

    def test_primer_is_validated_but_never_counted_or_gated(self) -> None:
        trace = ["event=daemon_ready socket=/tmp/control.sock\n"]
        trace.extend(self._cycle(
            1,
            class_name="cold",
            latency_ns="900000000",
            metric_status="valid",
        ))
        trace.extend(self._warm_cycle(2, 10_000_000))

        result = analyze_latency.analyze(trace, expected_runs=1)

        activation = result.metrics["warm_activation_ns"]
        assert activation is not None
        self.assertEqual(activation.samples, 1)
        self.assertEqual(activation.max_ns, 10_000_000)

    def test_legacy_millisecond_latency_is_explicitly_non_gating(self) -> None:
        with (FIXTURES / "legacy-non-gating.log").open(encoding="utf-8") as trace:
            with self.assertRaises(analyze_latency.TraceValidationError) as raised:
                analyze_latency.analyze(trace, expected_runs=1)

        self.assertIn("latency_ms is non-gating legacy data", "\n".join(raised.exception.errors))

    def test_cold_invalid_or_unsynced_measured_frames_are_rejected(self) -> None:
        variants = (
            ("cold", "valid", "true", "class=warm"),
            ("warm", "clock_changed", "true", "metric_status=valid"),
            ("warm", "valid", "false", "sync_output=true"),
        )
        for class_name, status, sync_output, expected_error in variants:
            with self.subTest(expected_error=expected_error):
                trace = ["event=daemon_ready socket=/tmp/control.sock\n"]
                trace.extend(self._primer(1))
                trace.extend(
                    self._cycle(
                        2,
                        class_name=class_name,
                        latency_ns="10000000",
                        metric_status=status,
                        sync_output=sync_output,
                    )
                )
                with self.assertRaises(analyze_latency.TraceValidationError) as raised:
                    analyze_latency.analyze(trace, expected_runs=1)
                self.assertIn(expected_error, "\n".join(raised.exception.errors))

    def test_mixed_duplicate_and_missing_lifecycle_are_rejected(self) -> None:
        with (FIXTURES / "missing-hide.log").open(encoding="utf-8") as trace:
            with self.assertRaises(analyze_latency.TraceValidationError) as raised:
                analyze_latency.analyze(trace, expected_runs=1)
        self.assertIn(
            "expected exactly one event=overlay_hidden, found 0",
            "\n".join(raised.exception.errors),
        )

        mixed = ["event=daemon_ready socket=/tmp/control.sock\n"]
        mixed.extend(self._primer(1))
        mixed.extend(self._warm_cycle(2, 10_000_000))
        mixed.insert(-1, "event=release invocation_id=2\n")
        with self.assertRaises(analyze_latency.TraceValidationError) as raised:
            analyze_latency.analyze(mixed, expected_runs=1)
        self.assertIn("mixed lifecycle", "\n".join(raised.exception.errors))

    def test_server_ack_hide_is_not_visual_completion(self) -> None:
        trace = ["event=daemon_ready socket=/tmp/control.sock\n"]
        trace.extend(self._primer(1))
        trace.extend(self._warm_cycle(2, 10_000_000, hidden_kind="server_ack"))

        with self.assertRaises(analyze_latency.TraceValidationError) as raised:
            analyze_latency.analyze(trace, expected_runs=1)

        self.assertIn(
            "hidden_kind=presentation, found server_ack",
            "\n".join(raised.exception.errors),
        )

    def test_duplicate_daemon_ready_and_uncorrelated_activation_failure_fail(self) -> None:
        trace = [
            "event=daemon_ready socket=/tmp/one\n",
            "event=daemon_ready socket=/tmp/two\n",
            "event=activation_failed stage=hyprland\n",
        ]
        trace.extend(self._primer(1))
        trace.extend(self._warm_cycle(2, 10_000_000))

        with self.assertRaises(analyze_latency.TraceValidationError) as raised:
            analyze_latency.analyze(trace, expected_runs=1)

        errors = "\n".join(raised.exception.errors)
        self.assertIn("found 2", errors)
        self.assertIn("event=activation_failed has no invocation_id", errors)
        self.assertIn("uncorrelated failure event=activation_failed", errors)

    def test_release_lifecycle_is_separate_and_explicit(self) -> None:
        trace = ["event=daemon_ready socket=/tmp/control.sock\n"]
        trace.extend(
            line.replace("event=cancel", "event=release") for line in self._primer(1)
        )
        trace.extend(
            line.replace("event=cancel", "event=release")
            for line in self._warm_cycle(2, 10_000_000)
        )

        result = analyze_latency.analyze(trace, expected_runs=1, terminal="release")

        self.assertIn("release_to_hide_ns", result.metrics)
        self.assertNotIn("cancel_to_hide_ns", result.metrics)

    def test_single_daemon_presentation_source_and_safe_cancel_are_mandatory(self) -> None:
        cases: list[tuple[list[str], str]] = []

        no_ready = self._primer(1)
        no_ready.extend(self._warm_cycle(2, 10_000_000))
        cases.append((no_ready, "exactly one event=daemon_ready, found 0"))

        bad_primer_source = ["event=daemon_ready socket=/tmp/control.sock\n"]
        bad_primer_source.extend(self._primer(1))
        bad_primer_source[2] = bad_primer_source[2].replace(
            "source=wp_presentation", "source=frame_callback"
        )
        bad_primer_source.extend(self._warm_cycle(2, 10_000_000))
        cases.append((bad_primer_source, "primer invocation 1: first_frame requires source=wp_presentation"))

        bad_primer_sync = ["event=daemon_ready socket=/tmp/control.sock\n"]
        bad_primer_sync.extend(self._primer(1))
        bad_primer_sync[2] = bad_primer_sync[2].replace(
            "sync_output=true", "sync_output=false"
        )
        bad_primer_sync.extend(self._warm_cycle(2, 10_000_000))
        cases.append((bad_primer_sync, "primer invocation 1: first_frame requires sync_output=true"))

        bad_measured_source = ["event=daemon_ready socket=/tmp/control.sock\n"]
        bad_measured_source.extend(self._primer(1))
        measured = self._warm_cycle(2, 10_000_000)
        measured[1] = measured[1].replace(
            "source=wp_presentation", "source=frame_callback"
        )
        bad_measured_source.extend(measured)
        cases.append((bad_measured_source, "measured first_frame requires source=wp_presentation"))

        wrong_cancel_reason = ["event=daemon_ready socket=/tmp/control.sock\n"]
        wrong_cancel_reason.extend(self._primer(1))
        measured = self._warm_cycle(2, 10_000_000)
        measured[2] = measured[2].replace("ShortcutBackend", "CompositorDisconnected")
        wrong_cancel_reason.extend(measured)
        cases.append((wrong_cancel_reason, "benchmark cancel requires reason=ShortcutBackend"))

        action_leak = ["event=daemon_ready socket=/tmp/control.sock\n"]
        action_leak.extend(self._primer(1))
        measured = self._warm_cycle(2, 10_000_000)
        measured.insert(3, "event=action_started invocation_id=2 ticket=1\n")
        action_leak.extend(measured)
        cases.append((action_leak, "must not emit event=action_started"))

        for field_name, bad_value, expected_error in (
            ("source", "frame_callback", "overlay_hidden requires source=wp_presentation"),
            ("metric_status", "clock_changed", "overlay_hidden requires metric_status=valid"),
            ("sync_output", "false", "overlay_hidden requires sync_output=true"),
        ):
            bad_hide = ["event=daemon_ready socket=/tmp/control.sock\n"]
            bad_hide.extend(self._primer(1))
            measured = self._warm_cycle(2, 10_000_000)
            measured[3] = measured[3].replace(
                f"{field_name}=" + (
                    "wp_presentation" if field_name == "source" else "valid" if field_name == "metric_status" else "true"
                ),
                f"{field_name}={bad_value}",
            )
            bad_hide.extend(measured)
            cases.append((bad_hide, expected_error))

        for trace, expected_error in cases:
            with self.subTest(expected_error=expected_error):
                with self.assertRaises(analyze_latency.TraceValidationError) as raised:
                    analyze_latency.analyze(trace, expected_runs=1)
                self.assertIn(expected_error, "\n".join(raised.exception.errors))

    def test_gate_failure_returns_one_and_json_is_machine_readable(self) -> None:
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            exit_code = analyze_latency.main(
                [
                    str(FIXTURES / "valid-benchmark.log"),
                    "--expected-runs",
                    "3",
                    "--activation-p95-ns",
                    "20000000",
                    "--json",
                ]
            )

        report = json.loads(stdout.getvalue())
        self.assertEqual(exit_code, 1)
        self.assertEqual(report["status"], "fail")
        self.assertEqual(report["metrics"]["warm_activation_ns"]["gate"], "fail")

    def test_invalid_cli_trace_has_clear_nonzero_failure(self) -> None:
        completed = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                str(FIXTURES / "missing-hide.log"),
                "--expected-runs",
                "1",
            ],
            check=False,
            capture_output=True,
            text=True,
        )

        self.assertEqual(completed.returncode, 2)
        self.assertIn("expected exactly one event=overlay_hidden", completed.stderr)

    @classmethod
    def _primer(cls, invocation_id: int) -> list[str]:
        return cls._cycle(
            invocation_id,
            class_name="cold",
            latency_ns="unknown",
            metric_status="primer_clock_unavailable",
        )

    @classmethod
    def _warm_cycle(
        cls,
        invocation_id: int,
        latency_ns: int,
        *,
        hidden_kind: str = "presentation",
    ) -> list[str]:
        return cls._cycle(
            invocation_id,
            class_name="warm",
            latency_ns=str(latency_ns),
            metric_status="valid",
            hidden_kind=hidden_kind,
        )

    @staticmethod
    def _cycle(
        invocation_id: int,
        *,
        class_name: str,
        latency_ns: str,
        metric_status: str,
        sync_output: str = "true",
        hidden_kind: str = "presentation",
    ) -> list[str]:
        return [
            f"event=press invocation_id={invocation_id}\n",
            f"event=first_frame invocation_id={invocation_id} "
            f"source=wp_presentation class={class_name} "
            f"latency_ns={latency_ns} metric_status={metric_status} "
            f"sync_output={sync_output}\n",
            f"event=cancel invocation_id={invocation_id} reason=ShortcutBackend\n",
            f"event=overlay_hidden invocation_id={invocation_id} "
            f"source=wp_presentation hidden_kind={hidden_kind} latency_ns=1000000 "
            f"metric_status=valid sync_output=true\n",
        ]


if __name__ == "__main__":
    unittest.main()
