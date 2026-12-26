#!/usr/bin/env python3
"""Unit tests for tools/bench_budget.py and tools/linux-bench-budget.json."""
from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import math
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TOOLS_DIR = ROOT / "tools"
BUDGET_PATH = TOOLS_DIR / "linux-bench-budget.json"

SPEC = importlib.util.spec_from_file_location("bench_budget", TOOLS_DIR / "bench_budget.py")
bench_budget = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench_budget)


def _write_json(path: Path, data: object) -> Path:
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    return path


def _run_main(argv: list[str]) -> tuple[int, str, str]:
    stdout = io.StringIO()
    stderr = io.StringIO()
    with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        code = bench_budget.main(argv)
    return code, stdout.getvalue(), stderr.getvalue()


def _sample_report(
    benchmarks: dict | None = None,
    idle_group: dict | None = None,
    *,
    key: str = "benchmarks",
) -> dict:
    payload: dict = {"protocol": bench_budget.PROTOCOL} if key == "benchmarks" else {}
    payload[key] = (
        benchmarks
        if benchmarks is not None
        else {
            "ten_step_pipeline": {
                "median_ms": 10.0,
                "p95_ms": 12.0,
                "max_rss_kb": 8192,
                "runs": 10,
            },
            "applet_100": {
                "median_ms": 3.0,
                "p95_ms": 3.5,
                "max_rss_kb": 6144,
                "runs": 10,
            },
        }
    )
    if idle_group is not None:
        payload["parallel_native_idle_group"] = idle_group
    return payload


class CommittedBudgetTests(unittest.TestCase):
    def test_linux_bench_budget_validates_and_covers_all_benchmarks(self):
        budget = bench_budget.load_budget(BUDGET_PATH)
        self.assertIsInstance(budget.get("note"), str)
        self.assertTrue("measured" in budget["note"] or "234c1fc" in budget["note"])
        for name, _, _, _ in bench_budget.BENCHMARKS:
            self.assertIn(f"{name}_median_ms", budget)
            self.assertGreater(budget[f"{name}_median_ms"], 0)
            self.assertIn(f"{name}_max_rss_kb", budget)
            self.assertGreater(budget[f"{name}_max_rss_kb"], 0)
        self.assertEqual(budget["parallel_each_10000_max_threads"], 65)
        self.assertGreater(budget["parallel_native_idle_group_max_wakeups_per_sec"], 0)
        self.assertLessEqual(budget["ten_step_pipeline_median_ms"], 15.0)
        self.assertLessEqual(budget["applet_100_median_ms"], 5.0)
        self.assertLessEqual(budget["pipe_1mb_median_ms"], 15.0)

    def test_execute_command_preserved(self):
        self.assertEqual(
            bench_budget.execute_command("execute", "run.program", None),
            ["execute", "run", "run.program"],
        )
        self.assertEqual(
            bench_budget.execute_command("execute", "run.program", "manifests"),
            ["execute", "run", "run.program", "--manifest-dir", "manifests"],
        )


class CheckReportTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="bench-budget-test-")
        self.root = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def test_exact_boundary_values_pass(self):
        budget = bench_budget.load_budget(BUDGET_PATH)
        report_path = _write_json(
            self.root / "boundary.json",
            _sample_report(
                {
                    "ten_step_pipeline": {
                        "median_ms": budget["ten_step_pipeline_median_ms"],
                        "p95_ms": 14.0,
                        "max_rss_kb": budget["ten_step_pipeline_max_rss_kb"],
                        "runs": 10,
                    },
                    "parallel_each_10000": {
                        "median_ms": budget["parallel_each_10000_median_ms"],
                        "max_rss_kb": budget["parallel_each_10000_max_rss_kb"],
                        "max_threads": budget["parallel_each_10000_max_threads"],
                        "runs": 5,
                    },
                },
                idle_group={
                    "wake_rate_per_sec": budget["parallel_native_idle_group_max_wakeups_per_sec"] + 0.05,
                    "wake_count": 101,
                    "elapsed_s": 10.0,
                },
            ),
        )
        code, stdout, stderr = _run_main(
            ["--check-report", str(report_path), "--budget", str(BUDGET_PATH), "--json"]
        )
        self.assertEqual(code, bench_budget.EXIT_OK, stderr)
        self.assertEqual(stderr, "")
        payload = json.loads(stdout)
        self.assertEqual(payload["protocol"], "execute.bench-budget/1")
        self.assertEqual(payload["mode"], "check-report")
        self.assertEqual(payload["status"], "pass")
        self.assertEqual(payload["summary"]["failed"], 0)
        self.assertGreaterEqual(payload["summary"]["passed"], 6)

    def test_latency_rss_thread_and_wake_breaches_exit_1(self):
        budget_path = _write_json(
            self.root / "budget.json",
            {
                "applet_100_median_ms": 4.2,
                "applet_100_p95_ms": 5.0,
                "applet_100_max_rss_kb": 10240,
                "parallel_each_10000_median_ms": 1500.0,
                "parallel_each_10000_max_threads": 65,
                "parallel_native_idle_group_max_wakeups_per_sec": 10.0,
            },
        )
        report_path = _write_json(
            self.root / "breach.json",
            _sample_report(
                {
                    "applet_100": {
                        "median_ms": 4.21,
                        "p95_ms": 5.5,
                        "max_rss_kb": 10241,
                        "runs": 10,
                    },
                    "parallel_each_10000": {
                        "median_ms": 1000.0,
                        "max_threads": 66,
                        "runs": 5,
                    },
                },
                idle_group={
                    "wake_rate_per_sec": 10.5,
                    "wake_count": 105,
                    "elapsed_s": 10.0,
                },
            ),
        )
        code, stdout, stderr = _run_main(
            ["--check-report", str(report_path), "--budget", str(budget_path), "--json"]
        )
        self.assertEqual(code, bench_budget.EXIT_BREACH)
        payload = json.loads(stdout)
        self.assertEqual(payload["status"], "fail")
        self.assertEqual(payload["summary"]["failed"], 5)
        self.assertEqual(len(payload["failures"]), 5)
        self.assertIn("applet_100 median", stderr)
        self.assertIn("applet_100 p95", stderr)
        self.assertIn("applet_100 peak RSS", stderr)
        self.assertIn("peak threads 66", stderr)
        self.assertIn("wake rate 10.5/s", stderr)

    def test_microsecond_inputs_and_budgets_are_enforced(self):
        budget_path = _write_json(
            self.root / "us_budget.json",
            {
                "applet_100_median_us": 4200,
                "applet_100_p95_us": 5000,
            },
        )
        pass_path = _write_json(
            self.root / "us_pass.json",
            {"benchmarks": {"applet_100": {"median_us": 4100, "p95_us": 5000}}},
        )
        fail_path = _write_json(
            self.root / "us_fail.json",
            {"benchmarks": {"applet_100": {"median_us": 4250, "p95_us": 4900}}},
        )
        code, stdout, _ = _run_main(
            ["--check-report", str(pass_path), "--budget", str(budget_path), "--json"]
        )
        self.assertEqual(code, 0)
        data = json.loads(stdout)
        self.assertAlmostEqual(data["benchmarks"]["applet_100"]["median_ms"], 4.1)
        self.assertAlmostEqual(data["benchmarks"]["applet_100"]["median_us"], 4100.0)

        code, stdout, _ = _run_main(
            ["--check-report", str(fail_path), "--budget", str(budget_path), "--json"]
        )
        self.assertEqual(code, 1)
        self.assertIn("4250.0 us", json.loads(stdout)["failures"][0])

    def test_results_alias_unbounded_and_skipped_rss(self):
        budget_path = _write_json(
            self.root / "null_budget.json",
            {
                "custom_bench_median_ms": None,
                "custom_bench_max_rss_kb": 1024,
            },
        )
        report_path = _write_json(
            self.root / "results_alias.json",
            _sample_report(
                {"custom_bench": {"median_ms": 12.5, "max_rss_kb": None, "runs": 3}},
                key="results",
            ),
        )
        code, stdout, stderr = _run_main(
            ["--check-report", str(report_path), "--budget", str(budget_path), "--json"]
        )
        self.assertEqual(code, 0, stderr)
        payload = json.loads(stdout)
        self.assertEqual(payload["summary"]["unbounded"], 1)
        self.assertEqual(payload["summary"]["skipped"], 1)
        self.assertEqual(payload["summary"]["failed"], 0)

    def test_markdown_and_output_files(self):
        report_path = _write_json(self.root / "r.json", _sample_report())
        json_out = self.root / "out" / "report.json"
        md_out = self.root / "out" / "report.md"
        code, stdout, stderr = _run_main(
            [
                "--check-report",
                str(report_path),
                "--budget",
                str(BUDGET_PATH),
                "--markdown",
                "--json-out",
                str(json_out),
                "--md-out",
                str(md_out),
            ]
        )
        self.assertEqual(code, 0, stderr)
        self.assertIn("## Benchmark Budget Report", stdout)
        self.assertIn("execute.bench-budget/1", stdout)
        self.assertIn("`ten_step_pipeline`", stdout)
        self.assertIn("10.000 ms (10000.0 us)", stdout)
        self.assertIn("8192 KiB", stdout)
        self.assertEqual(stdout, md_out.read_text(encoding="utf-8"))
        saved = json.loads(json_out.read_text(encoding="utf-8"))
        self.assertEqual(saved["protocol"], "execute.bench-budget/1")
        self.assertEqual(saved["status"], "pass")


class CompareReportTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="bench-compare-test-")
        self.root = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def test_compare_tolerance_boundary_passes(self):
        base = _write_json(
            self.root / "base.json",
            _sample_report(
                {"ten_step_pipeline": {"median_ms": 10.0, "p95_ms": 12.0, "max_rss_kb": 10000}}
            ),
        )
        cand = _write_json(
            self.root / "cand.json",
            _sample_report(
                {"ten_step_pipeline": {"median_ms": 10.5, "p95_ms": 12.6, "max_rss_kb": 10500}}
            ),
        )
        code, stdout, stderr = _run_main(
            ["--compare", str(base), str(cand), "--tolerance", "5", "--json"]
        )
        self.assertEqual(code, 0, stderr)
        payload = json.loads(stdout)
        self.assertEqual(payload["protocol"], "execute.bench-budget/1")
        self.assertEqual(payload["mode"], "compare")
        self.assertEqual(payload["tolerance_pct"], 5.0)
        self.assertEqual(payload["status"], "pass")
        self.assertEqual(payload["summary"]["failed"], 0)
        self.assertEqual(payload["summary"]["passed"], 3)

    def test_compare_detects_latency_and_rss_regressions(self):
        base = _write_json(
            self.root / "base.json",
            _sample_report(
                {
                    "ten_step_pipeline": {"median_ms": 10.0, "max_rss_kb": 8000, "max_threads": 10},
                    "applet_100": {"median_ms": 3.0, "max_rss_kb": 6000},
                },
                idle_group={"wake_rate_per_sec": 0.0, "wake_count": 0, "elapsed_s": 10.0},
            ),
        )
        cand = _write_json(
            self.root / "cand.json",
            _sample_report(
                {
                    "ten_step_pipeline": {"median_ms": 11.1, "max_rss_kb": 9000, "max_threads": 12},
                    "applet_100": {"median_ms": 2.5, "max_rss_kb": 5800},
                },
                idle_group={"wake_rate_per_sec": 0.5, "wake_count": 5, "elapsed_s": 10.0},
            ),
        )
        code, stdout, stderr = _run_main(
            ["--compare", str(base), str(cand), "--tolerance", "10", "--markdown"]
        )
        self.assertEqual(code, 1)
        self.assertIn("| Benchmark | Metric | Baseline | Candidate | Delta | Change | Status |", stdout)
        self.assertIn("+11.00%", stdout)
        self.assertIn("+12.50%", stdout)
        self.assertIn("### Failures", stdout)
        self.assertIn("ten_step_pipeline median_ms regressed", stderr)
        self.assertIn("ten_step_pipeline max_rss_kb regressed", stderr)
        self.assertIn("ten_step_pipeline max_threads regressed", stderr)
        self.assertIn("wake_rate_per_sec regressed", stderr)
        self.assertNotIn("applet_100", stderr)

    def test_compare_with_budget_enforces_both(self):
        budget_path = _write_json(
            self.root / "b.json",
            {"applet_100_median_ms": 4.2, "applet_100_max_rss_kb": 10240},
        )
        base = _write_json(
            self.root / "base.json",
            _sample_report({"applet_100": {"median_ms": 4.1, "max_rss_kb": 9000}}),
        )
        cand = _write_json(
            self.root / "cand.json",
            _sample_report({"applet_100": {"median_ms": 4.3, "max_rss_kb": 9000}}),
        )
        # +4.88% is within 10% tolerance, but 4.3 ms breaches 4.2 ms budget.
        code, stdout, stderr = _run_main(
            [
                "--compare",
                str(base),
                str(cand),
                "--tolerance",
                "10",
                "--budget",
                str(budget_path),
                "--json",
            ]
        )
        self.assertEqual(code, 1)
        payload = json.loads(stdout)
        self.assertEqual(payload["summary"]["failed"], 0)
        self.assertEqual(payload["summary"]["budget_checks"]["failed"], 1)
        self.assertIn("exceeds 4.2 ms", stderr)

    def test_compare_tracks_missing_benchmarks_and_zero_overlap(self):
        base = _write_json(
            self.root / "base.json",
            _sample_report(
                {
                    "ten_step_pipeline": {"median_ms": 10.0},
                    "only_in_base": {"median_ms": 1.0},
                }
            ),
        )
        cand = _write_json(
            self.root / "cand.json",
            _sample_report(
                {
                    "ten_step_pipeline": {"median_ms": 9.0},
                    "only_in_cand": {"median_ms": 2.0},
                }
            ),
        )
        code, stdout, _ = _run_main(["--compare", str(base), str(cand), "--json"])
        self.assertEqual(code, 0)
        payload = json.loads(stdout)
        self.assertEqual(payload["missing_in_candidate"], ["only_in_base"])
        self.assertEqual(payload["missing_in_baseline"], ["only_in_cand"])

        disjoint = _write_json(
            self.root / "disjoint.json",
            _sample_report({"other": {"median_ms": 5.0}}),
        )
        code, _, stderr = _run_main(["--compare", str(base), str(disjoint)])
        self.assertEqual(code, bench_budget.EXIT_INVALID)
        self.assertIn("no common benchmarks", stderr)

    def test_compare_accepts_default_zero_tolerance_and_text_output(self):
        base = _write_json(
            self.root / "base.json",
            _sample_report({"applet_100": {"median_ms": 3.0, "max_rss_kb": 6000}}),
        )
        cand = _write_json(
            self.root / "cand.json",
            _sample_report({"applet_100": {"median_ms": 3.0, "max_rss_kb": 6000}}),
        )
        code, stdout, stderr = _run_main(["--compare", str(base), str(cand)])
        self.assertEqual(code, 0, stderr)
        self.assertIn("tolerance +0%", stdout)
        self.assertIn("[PASS]", stdout)


class InvalidInputTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="bench-invalid-test-")
        self.root = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def test_missing_and_corrupt_files_exit_2(self):
        missing = self.root / "does-not-exist.json"
        corrupt = self.root / "corrupt.json"
        corrupt.write_text("{not valid json", encoding="utf-8")
        array_file = _write_json(self.root / "array.json", [1, 2, 3])
        valid_report = _write_json(self.root / "valid.json", _sample_report())

        for argv in (
            ["--check-report", str(missing), "--budget", str(BUDGET_PATH)],
            ["--check-report", str(valid_report), "--budget", str(missing)],
            ["--check-report", str(corrupt), "--budget", str(BUDGET_PATH)],
            ["--check-report", str(array_file), "--budget", str(BUDGET_PATH)],
            ["--compare", str(missing), str(valid_report)],
            ["--compare", str(valid_report), str(corrupt)],
        ):
            code, _, _ = _run_main(argv)
            self.assertEqual(code, bench_budget.EXIT_INVALID, argv)

    def test_invalid_schema_values_rejected(self):
        cases = [
            {"protocol": "execute.wrong/99", "benchmarks": {"a": {"median_ms": 1.0}}},
            {"benchmarks": {}},
            {"not_benchmarks": {}},
            {"benchmarks": {"a": {"median_ms": True}}},
            {"benchmarks": {"a": {"median_ms": -1.0}}},
            {"benchmarks": {"a": {"median_ms": 1.0, "max_rss_kb": False}}},
            {"benchmarks": {"a": {"median_ms": 1.0, "median_us": 5000.0}}},
            {"benchmarks": {"a": {"median_ms": 1.0, "runs": 0}}},
            {"benchmarks": {"a": {"median_ms": 1.0, "runs": True}}},
            {"benchmarks": {"a": {"median_ms": 1.0, "max_threads": 0}}},
            {"benchmarks": {"a": {"median_ms": 1.0, "max_threads": True}}},
            {"benchmarks": {"a": {}}},
        ]
        for idx, doc in enumerate(cases):
            with self.subTest(case=idx, doc=doc):
                with self.assertRaises(ValueError):
                    bench_budget.normalize_report(doc)

    def test_invalid_budget_values_rejected(self):
        for doc in (
            [],
            {"ten_step_pipeline_median_ms": True},
            {"ten_step_pipeline_median_ms": 0},
            {"ten_step_pipeline_median_ms": -5.0},
            {"ten_step_pipeline_median_ms": math.nan},
            {"ten_step_pipeline_median_ms": math.inf},
            {"ten_step_pipeline_median_ms": "10"},
            {"note": 123},
        ):
            with self.subTest(doc=doc):
                with self.assertRaises(ValueError):
                    bench_budget.validate_budget(doc)

    def test_invalid_cli_combinations_exit_2(self):
        valid = _write_json(self.root / "valid.json", _sample_report())
        for argv in (
            ["--check-report", str(valid)],
            ["--check-report", str(valid), "--budget", str(BUDGET_PATH), "--json", "--markdown"],
            ["--check-report", str(valid), "--compare", str(valid), str(valid)],
            ["--compare", str(valid), str(valid), "--tolerance", "-1"],
            ["--compare", str(valid), str(valid), "--tolerance", "nan"],
            [],
            [str(self.root / "no-such-bin"), str(BUDGET_PATH)],
        ):
            code, _, _ = _run_main(argv)
            self.assertEqual(code, bench_budget.EXIT_INVALID, argv)


if __name__ == "__main__":
    unittest.main()
