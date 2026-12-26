"""Unit tests for benchmarks/graph_scale/scale_bench.py (#372)."""

from __future__ import annotations

import io
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import scale_bench  # noqa: E402


class _FakeProcess:
    def __init__(
        self,
        pid: int,
        stdout_lines: list[str],
        stderr_lines: list[str],
        exit_code: int | None = None,
    ) -> None:
        self.pid = pid
        self.stdout = io.StringIO("".join(stdout_lines))
        self.stderr = io.StringIO("".join(stderr_lines))
        self._exit_code = exit_code
        self.returncode = exit_code
        self.terminated = False

    def poll(self) -> int | None:
        return self._exit_code

    def send_signal(self, _sig: int) -> None:
        self.terminated = True
        self._exit_code = 0
        self.returncode = 0

    def wait(self, timeout: float | None = None) -> int:
        if self._exit_code is None:
            self._exit_code = 0
        self.returncode = self._exit_code
        return self._exit_code

    def kill(self) -> None:
        self._exit_code = -9
        self.returncode = -9


def _write_fake_proc(
    proc_root: Path,
    pid: int,
    *,
    comm: str = "flow (worker)",
    utime: int = 10,
    stime: int = 5,
    rss_kb: int = 65536,
    threads: int = 104,
    fd_count: int = 12,
) -> None:
    pdir = proc_root / str(pid)
    (pdir / "fd").mkdir(parents=True, exist_ok=True)
    # Build a minimal valid /proc/<pid>/stat with space+parens in comm.
    fields = ["S"] + ["0"] * 10 + [str(utime), str(stime)] + ["0"] * 5
    (pdir / "stat").write_text(f"{pid} ({comm}) " + " ".join(fields) + "\n", encoding="utf-8")
    (pdir / "status").write_text(
        f"Name:\t{comm}\nThreads:\t{threads}\nVmRSS:\t{rss_kb} kB\n",
        encoding="utf-8",
    )
    for idx in range(fd_count):
        (pdir / "fd" / str(idx)).write_text("", encoding="utf-8")


class GraphGenerationTests(unittest.TestCase):
    def test_timer_graph_counts_for_100_300_1000(self) -> None:
        for size in (100, 300, 1000):
            text = scale_bench.generate_timer_graph(size, interval_ms=500)
            lines = text.strip().splitlines()
            self.assertEqual(lines[0], f"graph scale_timers_{size}")
            self.assertEqual(lines[-1], "end graph")
            timer_lines = [line for line in lines if line.strip().startswith("every ")]
            self.assertEqual(len(timer_lines), size)
            self.assertIn("every 500 milliseconds as timer_0000", timer_lines[0])
            self.assertIn(f"timer_{size - 1:04d}", timer_lines[-1])

    def test_pipeline_graph_exact_node_count_even_and_odd(self) -> None:
        for size, expected_edges in ((100, 50), (300, 150), (1000, 500), (101, 50)):
            text = scale_bench.generate_pipeline_graph(
                size,
                interval_ms=250,
                sink_applet="metrics.sink",
                sink_input="event",
                capacity=32,
                policy="drop oldest",
            )
            lines = text.strip().splitlines()
            self.assertEqual(lines[0], f"graph scale_pipeline_{size}")
            self.assertEqual(lines[-1], "end graph")
            timers = [line for line in lines if line.strip().startswith("every ")]
            stages = [line for line in lines if line.strip().startswith("run ")]
            edges = [line for line in lines if line.strip().startswith("bind ")]
            self.assertEqual(len(timers) + len(stages), size)
            self.assertEqual(len(edges), expected_edges)
            self.assertIn("with capacity 32 drop oldest", edges[0])

    def test_invalid_generation_inputs_rejected(self) -> None:
        with self.assertRaises(ValueError):
            scale_bench.generate_timer_graph(0)
        with self.assertRaises(ValueError):
            scale_bench.generate_timer_graph(10, interval_ms=0)
        with self.assertRaises(ValueError):
            scale_bench.generate_pipeline_graph(10, policy="drop random")
        with self.assertRaises(ValueError):
            scale_bench.generate_pipeline_graph(10, sink_applet="bad applet")
        with self.assertRaises(ValueError):
            scale_bench.generate_graph(10, topology="mesh")

    def test_write_graph_suite_creates_expected_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            paths = scale_bench.write_graph_suite(
                Path(tmp),
                sizes=(100, 300, 1000),
                topology="timers",
            )
            self.assertEqual(set(paths.keys()), {100, 300, 1000})
            for size, path in paths.items():
                self.assertTrue(path.exists())
                self.assertEqual(path.name, f"scale_timers_{size}.program")


class MetricParsingTests(unittest.TestCase):
    def test_parse_proc_stat_handles_spaces_and_parens_in_comm(self) -> None:
        fields = ["S"] + ["0"] * 10 + ["123", "45"] + ["0"] * 5
        stat_line = "4242 (flow (graph worker)) " + " ".join(fields) + "\n"
        self.assertEqual(scale_bench.parse_proc_stat_cpu_jiffies(stat_line), 168)

    def test_parse_proc_status_vm_rss_and_threads(self) -> None:
        status = "Name:\tflow\nThreads:\t312\nVmRSS:\t131072 kB\n"
        self.assertEqual(scale_bench.parse_proc_status_vm_rss_bytes(status), 131072 * 1024)
        self.assertEqual(scale_bench.parse_proc_status_threads(status), 312)

    def test_compute_idle_cpu_percent(self) -> None:
        self.assertAlmostEqual(
            scale_bench.compute_idle_cpu_percent(100, 125, elapsed_s=5.0, clk_tck=100),
            5.0,
        )
        self.assertEqual(scale_bench.compute_idle_cpu_percent(50, 40, elapsed_s=1.0), 0.0)
        self.assertEqual(scale_bench.compute_idle_cpu_percent(50, 60, elapsed_s=0.0), 0.0)

    def test_percentile_and_latency_summary(self) -> None:
        self.assertIsNone(scale_bench.percentile([], 50.0))
        self.assertAlmostEqual(scale_bench.percentile([1.0, 2.0, 3.0, 4.0, 5.0], 50.0) or 0.0, 3.0)
        self.assertAlmostEqual(scale_bench.percentile(list(range(1, 101)), 99.0) or 0.0, 99.01)

        summary = scale_bench.summarize_latencies([2.0, 4.0, 6.0, 8.0])
        self.assertEqual(summary["sample_count"], 4)
        self.assertEqual(summary["min_ms"], 2.0)
        self.assertEqual(summary["max_ms"], 8.0)
        self.assertEqual(summary["p50_ms"], 5.0)


class BudgetAndRunnerTests(unittest.TestCase):
    def _passing_metrics(self) -> dict:
        return {
            "nodes": 100,
            "admission_blocked": False,
            "error": None,
            "startup_ms": 120.0,
            "shutdown_ms": 45.0,
            "idle_cpu_percent": 1.2,
            "rss": {"total_bytes": 50_000_000, "peak_bytes": 50_000_000, "per_applet_bytes": 500_000},
            "fds": {"peak_active": 120, "per_applet": 1.2, "leaked": 0},
            "child_processes_leaked": 0,
            "event_latency_ms": {"sample_count": 20, "min_ms": 0.1, "p50_ms": 1.5, "p99_ms": 8.0, "max_ms": 9.0, "mean_ms": 2.0},
        }

    def test_evaluate_budgets_pass_and_fail(self) -> None:
        ok = scale_bench.evaluate_budgets(self._passing_metrics(), scale_bench.DEFAULT_BUDGETS)
        self.assertTrue(ok["passed"])

        bad = self._passing_metrics()
        bad["idle_cpu_percent"] = 25.0
        bad["fds"]["leaked"] = 3
        verdict = scale_bench.evaluate_budgets(bad, scale_bench.DEFAULT_BUDGETS)
        self.assertFalse(verdict["passed"])
        self.assertFalse(verdict["checks"]["max_idle_cpu_percent"]["passed"])
        self.assertFalse(verdict["checks"]["max_fd_leaked"]["passed"])
        self.assertTrue(verdict["checks"]["max_p50_latency_ms"]["passed"])

    def test_evaluate_budgets_rejects_admission_blocked_and_missing_latency(self) -> None:
        blocked = self._passing_metrics()
        blocked["admission_blocked"] = True
        self.assertFalse(scale_bench.evaluate_budgets(blocked, scale_bench.DEFAULT_BUDGETS)["passed"])

        no_events = self._passing_metrics()
        no_events["event_latency_ms"] = scale_bench.summarize_latencies([])
        verdict = scale_bench.evaluate_budgets(no_events, scale_bench.DEFAULT_BUDGETS)
        self.assertFalse(verdict["passed"])
        self.assertFalse(verdict["checks"]["max_p50_latency_ms"]["passed"])

    def test_run_size_benchmark_detects_admission_limit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            proc_root = Path(tmp) / "proc"
            _write_fake_proc(proc_root, 9001, rss_kb=10240, threads=1, fd_count=3)
            _write_fake_proc(proc_root, 0, rss_kb=1024, threads=1, fd_count=4)
            (proc_root / "self").symlink_to(proc_root / "0")
            graph_path = Path(tmp) / "scale_100.program"
            graph_path.write_text(scale_bench.generate_timer_graph(100), encoding="utf-8")

            def fake_popen(*_args, **_kwargs):
                return _FakeProcess(
                    9001,
                    stdout_lines=[],
                    stderr_lines=["error: graph node count 100 exceeds max_nodes 64\n"],
                    exit_code=1,
                )

            result = scale_bench.run_size_benchmark(
                Path("/nonexistent/flow"),
                graph_path,
                100,
                duration_s=0.05,
                interval_ms=100,
                budgets=scale_bench.DEFAULT_BUDGETS,
                proc_root=proc_root,
                sample_interval_s=0.01,
                popen_factory=fake_popen,
            )
            self.assertTrue(result["admission_blocked"])
            self.assertFalse(result["budget_check"]["passed"])
            self.assertIn("exceeds max_nodes 64", result["diagnostic"])

    def test_run_size_benchmark_records_events_and_proc_metrics(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            proc_root = Path(tmp) / "proc"
            _write_fake_proc(proc_root, 9002, rss_kb=102400, threads=105, fd_count=80)
            _write_fake_proc(proc_root, 0, rss_kb=1024, threads=1, fd_count=4)
            (proc_root / "self").symlink_to(proc_root / "0")
            graph_path = Path(tmp) / "scale_100.program"
            graph_path.write_text(scale_bench.generate_timer_graph(100), encoding="utf-8")

            stdout_lines = [
                json.dumps({"node": "timer_0000", "event": "tick", "value": 1}) + "\n",
                json.dumps({"node": "timer_0000", "event": "tick", "value": 2}) + "\n",
                json.dumps({"node": "timer_0001", "event": "tick", "value": 1}) + "\n",
                json.dumps({"node": "timer_0001", "event": "tick", "value": 2}) + "\n",
            ]

            def fake_popen(*_args, **_kwargs):
                return _FakeProcess(9002, stdout_lines=stdout_lines, stderr_lines=[], exit_code=None)

            result = scale_bench.run_size_benchmark(
                Path("/nonexistent/flow"),
                graph_path,
                100,
                duration_s=0.05,
                interval_ms=10,
                budgets=scale_bench.DEFAULT_BUDGETS,
                proc_root=proc_root,
                sample_interval_s=0.01,
                clk_tck=100,
                popen_factory=fake_popen,
            )
            self.assertFalse(result["admission_blocked"])
            self.assertEqual(result["events_observed"], 4)
            self.assertEqual(result["rss"]["peak_bytes"], 102400 * 1024)
            self.assertEqual(result["fds"]["leaked"], 0)
            self.assertEqual(result["event_latency_ms"]["sample_count"], 2)
            self.assertTrue(result["budget_check"]["passed"], result["budget_check"])

    def test_cli_generate_only_and_check_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            gen_dir = Path(tmp) / "graphs"
            report_path = Path(tmp) / "report.json"
            rc = scale_bench.main(
                [
                    "--generate-only",
                    str(gen_dir),
                    "--sizes",
                    "100,300,1000",
                    "--topology",
                    "pipeline",
                    "--output",
                    str(report_path),
                ]
            )
            self.assertEqual(rc, 0)
            summary = json.loads(report_path.read_text(encoding="utf-8"))
            self.assertEqual(set(summary["generated"].keys()), {"100", "300", "1000"})

            gate_report = Path(tmp) / "gate.json"
            gate_report.write_text(
                json.dumps({"schema_version": 1, "results": [self._passing_metrics()]}),
                encoding="utf-8",
            )
            self.assertEqual(scale_bench.main(["--check-report", str(gate_report)]), 0)

            bad_metrics = self._passing_metrics()
            bad_metrics["idle_cpu_percent"] = 99.0
            gate_report.write_text(
                json.dumps({"schema_version": 1, "results": [bad_metrics]}),
                encoding="utf-8",
            )
            self.assertEqual(scale_bench.main(["--check-report", str(gate_report)]), 1)


if __name__ == "__main__":
    unittest.main()
