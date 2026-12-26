#!/usr/bin/env python3
"""Unit tests for Omarchy desktop-perceived keybinding latency benchmarking (issue #438)."""
from __future__ import annotations

import importlib.util
import io
import json
import math
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from benchmarks import omarchy_success as harness  # noqa: E402


def _load_bash_compare():
    spec = importlib.util.spec_from_file_location("bash_compare_test_mod", ROOT / "tools" / "bash_compare.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


bash_compare = _load_bash_compare()


class SharedTimingAndStatsTests(unittest.TestCase):
    def test_percentile_nearest_rank_handles_p50_p95_p99_and_single_value(self):
        samples = list(range(1, 101))
        self.assertEqual(bash_compare.percentile_nearest_rank(samples, 0.50), 50)
        self.assertEqual(bash_compare.percentile_nearest_rank(samples, 0.95), 95)
        self.assertEqual(bash_compare.percentile_nearest_rank(samples, 0.99), 99)
        self.assertEqual(bash_compare.percentile_nearest_rank([42.5], 0.99), 42.5)
        with self.assertRaises(ValueError):
            bash_compare.percentile_nearest_rank([], 0.95)
        with self.assertRaises(ValueError):
            bash_compare.percentile_nearest_rank([1, 2], 0.0)
        with self.assertRaises(ValueError):
            bash_compare.percentile_nearest_rank([1, 2], 1.1)

    def test_latency_summary_reports_all_metrics_and_deterministic_ci(self):
        samples = [12.0, 4.0, 8.0, 10.0, 6.0, 14.0, 20.0, 5.0, 7.0, 9.0]
        first = bash_compare.latency_summary(samples)
        second = bash_compare.latency_summary(samples)
        self.assertEqual(first, second)
        self.assertEqual(first["sample_count"], 10)
        self.assertEqual(first["min_ms"], 4.0)
        self.assertEqual(first["max_ms"], 20.0)
        self.assertEqual(first["p50_ms"], 8.5)
        self.assertEqual(first["p95_ms"], 20.0)
        self.assertEqual(first["p99_ms"], 20.0)
        self.assertAlmostEqual(first["mean_ms"], 9.5)
        self.assertLessEqual(first["ci95_low_ms"], first["p50_ms"])
        self.assertGreaterEqual(first["ci95_high_ms"], first["p50_ms"])

        single = bash_compare.latency_summary([7.5])
        self.assertEqual(single["ci95_low_ms"], 7.5)
        self.assertEqual(single["ci95_high_ms"], 7.5)
        with self.assertRaises(ValueError):
            bash_compare.latency_summary([])

    def test_wilcoxon_and_sign_test_all_faster_slower_and_ties(self):
        base = [20.0, 22.0, 24.0, 26.0, 28.0, 30.0, 32.0, 34.0]
        faster = [b - 10.0 for b in base]
        result = bash_compare.wilcoxon_signed_rank_summary(base, faster)
        self.assertEqual(result["wilcoxon"]["n_nonzero"], 8)
        self.assertEqual(result["wilcoxon"]["zeros"], 0)
        self.assertEqual(result["wilcoxon"]["w_plus"], 0.0)
        self.assertEqual(result["wilcoxon"]["w_minus"], 36.0)
        self.assertEqual(result["wilcoxon"]["w_stat"], 0.0)
        self.assertEqual(result["wilcoxon"]["direction"], "candidate_faster")
        self.assertLess(result["wilcoxon"]["p_value_approx"], 0.05)
        self.assertEqual(result["sign_test"]["negative"], 8)
        self.assertEqual(result["sign_test"]["positive"], 0)
        # Exact two-sided binomial p-value for 8/8: 2 / 256 = 0.0078125
        self.assertAlmostEqual(result["sign_test"]["p_value_exact"], 2.0 / 256.0)

        slower = bash_compare.wilcoxon_signed_rank_summary(faster, base)
        self.assertEqual(slower["wilcoxon"]["direction"], "candidate_slower")
        self.assertEqual(slower["wilcoxon"]["w_minus"], 0.0)
        self.assertEqual(slower["wilcoxon"]["w_plus"], 36.0)

        tied = bash_compare.wilcoxon_signed_rank_summary(base, list(base))
        self.assertEqual(tied["wilcoxon"]["n_nonzero"], 0)
        self.assertEqual(tied["wilcoxon"]["zeros"], 8)
        self.assertIsNone(tied["wilcoxon"]["p_value_approx"])
        self.assertEqual(tied["wilcoxon"]["direction"], "tie")
        self.assertEqual(tied["wilcoxon"]["method"], "no_nonzero_pairs")
        self.assertEqual(tied["sign_test"]["p_value_exact"], 1.0)

    def test_wilcoxon_average_ranks_for_tied_magnitudes(self):
        # Absolute diffs are [2, 2, 4, 6]; ranks should be [1.5, 1.5, 3.0, 4.0].
        base = [10.0, 10.0, 10.0, 10.0]
        cand = [8.0, 12.0, 6.0, 4.0]
        result = bash_compare.wilcoxon_signed_rank_summary(base, cand)
        self.assertEqual(result["wilcoxon"]["w_plus"], 1.5)
        self.assertEqual(result["wilcoxon"]["w_minus"], 8.5)
        self.assertEqual(result["wilcoxon"]["w_stat"], 1.5)
        self.assertEqual(result["wilcoxon"]["direction"], "candidate_faster")

    def test_paired_comparison_summary_skips_zero_baseline_for_percent(self):
        paired = bash_compare.paired_comparison_summary([0.0, 10.0, 20.0], [5.0, 5.0, 10.0])
        self.assertEqual(paired["pair_count"], 3)
        self.assertEqual(paired["deltas_ms"], [5.0, -5.0, -10.0])
        self.assertEqual(paired["delta_pct"], [-50.0, -50.0])
        self.assertEqual(paired["median_delta_ms"], -5.0)
        self.assertEqual(paired["median_delta_pct"], -50.0)
        self.assertEqual(paired["wins"], 2)
        self.assertEqual(paired["losses"], 1)
        self.assertEqual(paired["ties"], 0)
        self.assertEqual(paired["outcome"], "win")

        with self.assertRaises(ValueError):
            bash_compare.paired_comparison_summary([1.0], [1.0, 2.0])
        with self.assertRaises(ValueError):
            bash_compare.paired_comparison_summary([], [])

    def test_hardware_metadata_includes_required_keys(self):
        meta = bash_compare.hardware_metadata()
        for key in (
            "os",
            "os_release",
            "platform",
            "architecture",
            "logical_cpu_count",
            "cpu_governor",
            "power_state",
            "desktop_session",
        ):
            self.assertIn(key, meta)
        for key in (
            "wayland_display_present",
            "hyprland_signature_present",
            "omarchy_path_present",
            "real_omarchy_session",
        ):
            self.assertIn(key, meta["desktop_session"])


class PerceptualBudgetTests(unittest.TestCase):
    def test_classify_perceptual_tier_boundaries(self):
        self.assertEqual(harness.classify_perceptual_tier(0.5), "single_frame_ideal")
        self.assertEqual(harness.classify_perceptual_tier(15.99), "single_frame_ideal")
        self.assertEqual(harness.classify_perceptual_tier(16.0), "imperceptible")
        self.assertEqual(harness.classify_perceptual_tier(49.99), "imperceptible")
        self.assertEqual(harness.classify_perceptual_tier(50.0), "interactive_ceiling")
        self.assertEqual(harness.classify_perceptual_tier(99.99), "interactive_ceiling")
        self.assertEqual(harness.classify_perceptual_tier(100.0), "over_ceiling")

    def test_resolve_scenario_budgets_and_validation(self):
        self.assertEqual(harness.resolve_scenario_budgets("single_frame_ideal"), {"p95_ms": 16.0})
        self.assertEqual(harness.resolve_scenario_budgets("imperceptible"), {"p95_ms": 50.0})
        self.assertEqual(harness.resolve_scenario_budgets("interactive_ceiling"), {"p95_ms": 100.0})
        self.assertEqual(
            harness.resolve_scenario_budgets(
                "imperceptible", p50_ms=16.0, p95_ms=50.0, p99_ms=90.0, max_ms=100.0
            ),
            {"p50_ms": 16.0, "p95_ms": 50.0, "p99_ms": 90.0, "max_ms": 100.0},
        )
        with self.assertRaises(ValueError):
            harness.resolve_scenario_budgets("unknown_tier")
        for bad in (0.0, -1.0, math.inf, math.nan):
            with self.assertRaises(ValueError):
                harness.resolve_scenario_budgets("imperceptible", p95_ms=bad)

    def test_evaluate_latency_budget_uses_strict_less_than(self):
        summary = {"p50_ms": 10.0, "p95_ms": 16.0, "p99_ms": 30.0, "max_ms": 40.0}
        fail_exact = harness.evaluate_latency_budget(summary, {"p95_ms": 16.0})
        self.assertFalse(fail_exact["passed"])
        self.assertFalse(fail_exact["checks"]["p95_ms"]["passed"])
        self.assertEqual(fail_exact["checks"]["p95_ms"]["margin_ms"], 0.0)
        self.assertEqual(len(fail_exact["failures"]), 1)

        passing = harness.evaluate_latency_budget(
            summary, {"p50_ms": 16.0, "p95_ms": 50.0, "p99_ms": 50.0, "max_ms": 100.0}
        )
        self.assertTrue(passing["passed"])
        self.assertEqual(passing["tier"], "imperceptible")
        self.assertEqual(passing["failures"], [])

        with self.assertRaises(ValueError):
            harness.evaluate_latency_budget({"p50_ms": 5.0}, {"p95_ms": 16.0})
        with self.assertRaises(ValueError):
            harness.evaluate_latency_budget(summary, {"median_ms": 16.0})


class DesktopLatencyRunnerTests(unittest.TestCase):
    def test_keybinding_inventory_and_hardware_only_scenarios(self):
        self.assertGreaterEqual(len(harness.KEYBINDING_SCENARIOS), 10)
        categories = {entry["category"] for entry in harness.KEYBINDING_SCENARIOS}
        self.assertTrue({"launcher", "toggle", "notification", "theme_switch"}.issubset(categories))
        hw_ids = {entry["id"] for entry in harness.HARDWARE_ONLY_SCENARIOS}
        self.assertIn("hw-01-monitor-hotplug", hw_ids)
        self.assertIn("hw-02-idle-listener-10m", hw_ids)

    def test_mock_runner_is_deterministic_and_excludes_warmups(self):
        calls = []

        def tracking_runner(scenario, arm, round_index, is_warmup):
            calls.append((scenario["id"], arm, round_index, is_warmup))
            return 25.0 if arm == "cold" else 5.0 if arm == "warm" else 55.0

        scenario = harness.KEYBINDING_SCENARIOS[0]
        result = harness.measure_keybinding_scenario(
            scenario,
            samples=8,
            warmups=2,
            runner=tracking_runner,
            include_bash=True,
        )
        warmup_calls = [c for c in calls if c[3]]
        measured_calls = [c for c in calls if not c[3]]
        self.assertEqual(len(warmup_calls), 6)
        self.assertEqual(len(measured_calls), 24)
        # First arm rotates across rounds.
        first_round_arms = [c[1] for c in measured_calls[:3]]
        second_round_arms = [c[1] for c in measured_calls[3:6]]
        self.assertNotEqual(first_round_arms, second_round_arms)

        self.assertEqual(result["arms"]["cold"]["summary_ms"]["p50_ms"], 25.0)
        self.assertEqual(result["arms"]["warm"]["summary_ms"]["p50_ms"], 5.0)
        self.assertEqual(result["arms"]["bash"]["summary_ms"]["p50_ms"], 55.0)
        self.assertEqual(result["paired"]["warm_vs_cold"]["median_delta_ms"], -20.0)
        self.assertEqual(result["paired"]["warm_vs_cold"]["outcome"], "win")
        self.assertEqual(result["paired"]["warm_vs_bash"]["median_delta_ms"], -50.0)
        self.assertEqual(result["paired"]["cold_vs_bash"]["median_delta_ms"], -30.0)
        self.assertTrue(result["budget_evaluation"]["warm"]["passed"])
        self.assertEqual(len(result["raw_interleaved_samples"]), 24)

    def test_measure_rejects_negative_or_nan_elapsed(self):
        scenario = harness.KEYBINDING_SCENARIOS[0]
        with self.assertRaises(ValueError):
            harness.measure_keybinding_scenario(
                scenario, samples=2, warmups=0, runner=lambda *_: -1.0
            )
        with self.assertRaises(ValueError):
            harness.measure_keybinding_scenario(
                scenario, samples=2, warmups=0, runner=lambda *_: math.nan
            )

    def test_dry_run_report_schema_and_determinism(self):
        first = harness.run_desktop_latency_benchmark(samples=10, warmups=2, dry_run=True, seed=1234)
        second = harness.run_desktop_latency_benchmark(samples=10, warmups=2, dry_run=True, seed=1234)

        self.assertEqual(first["schema"], harness.DESKTOP_LATENCY_SCHEMA)
        self.assertEqual(first["measurement_mode"], "dry_run")
        self.assertFalse(first["hardware_validated"])
        self.assertIn("dry_run_synthetic_runner", first["hardware_pending_reasons"])
        self.assertEqual(len(first["scenarios"]), len(harness.KEYBINDING_SCENARIOS))
        self.assertEqual(first["scenarios"], second["scenarios"])
        self.assertTrue(first["budget_summary"]["passed"])
        for hw_id in ("hw-01-monitor-hotplug", "hw-02-idle-listener-10m"):
            self.assertEqual(first["hardware_only_scenarios"][hw_id]["status"], "pending_hardware")
            self.assertFalse(first["hardware_only_scenarios"][hw_id]["measured"])
            self.assertIn(hw_id, first["pending_hardware_scenarios"])

    def test_live_mode_without_command_map_marks_scenarios_pending_hardware(self):
        report = harness.run_desktop_latency_benchmark(
            samples=3,
            warmups=1,
            dry_run=False,
            scenario_ids=["kb-01-launch-or-focus"],
        )
        self.assertEqual(report["measurement_mode"], "live")
        self.assertFalse(report["hardware_validated"])
        entry = report["scenarios"]["kb-01-launch-or-focus"]
        self.assertEqual(entry["status"], "pending_hardware")
        self.assertEqual(entry["pending_reason"], "missing_live_command_mapping")
        self.assertIn("kb-01-launch-or-focus", report["pending_hardware_scenarios"])

    def test_live_mode_with_mocked_subprocess_and_error_propagation(self):
        fake_completed = subprocess.CompletedProcess(["cmd"], 0, stdout=b"", stderr=b"")
        with patch.object(harness.subprocess, "run", return_value=fake_completed) as mock_run:
            report = harness.run_desktop_latency_benchmark(
                samples=3,
                warmups=1,
                dry_run=False,
                scenario_ids=["kb-01-launch-or-focus"],
                command_map={"kb-01-launch-or-focus": {"cold": ["echo", "c"], "warm": ["echo", "w"]}},
            )
        command_calls = [
            call.args[0]
            for call in mock_run.call_args_list
            if call.args and call.args[0] in (["echo", "c"], ["echo", "w"])
        ]
        self.assertEqual(len(command_calls), 8)
        self.assertEqual(command_calls.count(["echo", "c"]), 4)
        self.assertEqual(command_calls.count(["echo", "w"]), 4)
        self.assertEqual(report["scenarios"]["kb-01-launch-or-focus"]["status"], "measured")

        failed_completed = subprocess.CompletedProcess(["cmd"], 2, stdout=b"", stderr=b"boom")
        with patch.object(harness.subprocess, "run", return_value=failed_completed):
            with self.assertRaisesRegex(RuntimeError, "boom"):
                harness.run_subprocess_timed(["false"])

    def test_unknown_scenario_filter_raises(self):
        with self.assertRaises(ValueError):
            harness.run_desktop_latency_benchmark(
                samples=3, warmups=1, dry_run=True, scenario_ids=["does-not-exist"]
            )


class DesktopLatencyCliTests(unittest.TestCase):
    def test_cli_dry_run_and_check_budget_exit_codes(self):
        with tempfile.TemporaryDirectory() as tmp:
            report_path = Path(tmp) / "desktop-latency.json"
            out = io.StringIO()
            with redirect_stdout(out):
                code = harness.main(
                    [
                        "--desktop-latency",
                        "--dry-run",
                        "--samples",
                        "8",
                        "--warmups",
                        "2",
                        "--json-out",
                        str(report_path),
                    ]
                )
            self.assertEqual(code, 0)
            self.assertTrue(report_path.is_file())
            document = json.loads(report_path.read_text(encoding="utf-8"))
            self.assertEqual(document["schema"], harness.DESKTOP_LATENCY_SCHEMA)
            self.assertIn("Pending real Omarchy hardware:", out.getvalue())

            # Passes embedded budgets.
            out_pass = io.StringIO()
            with redirect_stdout(out_pass):
                self.assertEqual(harness.main(["--check-budget", str(report_path)]), 0)
            self.assertIn("PASS", out_pass.getvalue())

            # Fails strict budget override.
            out_fail = io.StringIO()
            with redirect_stdout(out_fail):
                self.assertEqual(
                    harness.main(["--check-budget", str(report_path), "--budget-p95-ms", "0.5"]),
                    1,
                )
            self.assertIn("FAIL", out_fail.getvalue())

            # Fails when --fail-on-pending is set with hardware-only scenarios pending.
            with redirect_stdout(io.StringIO()):
                self.assertEqual(
                    harness.main(["--check-budget", str(report_path), "--fail-on-pending"]),
                    1,
                )

            # --require-budget fails inline in --dry-run mode.
            with redirect_stdout(io.StringIO()):
                self.assertEqual(
                    harness.main(
                        [
                            "--desktop-latency",
                            "--dry-run",
                            "--samples",
                            "4",
                            "--warmups",
                            "1",
                            "--require-budget",
                            "--budget-p95-ms",
                            "0.5",
                        ]
                    ),
                    1,
                )

            # Invalid report schema returns exit code 2.
            bad_path = Path(tmp) / "bad.json"
            bad_path.write_text('{"schema": "wrong/1"}\n', encoding="utf-8")
            with redirect_stderr(io.StringIO()):
                self.assertEqual(harness.main(["--check-budget", str(bad_path)]), 2)

            # Missing report file returns exit code 2.
            with redirect_stderr(io.StringIO()):
                self.assertEqual(harness.main(["--check-budget", str(Path(tmp) / "missing.json")]), 2)

    def test_legacy_cli_mode_still_requires_candidate_binary(self):
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as ctx:
                harness.main([])
        self.assertEqual(ctx.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
