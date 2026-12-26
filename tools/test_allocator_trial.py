#!/usr/bin/env python3
"""Unit tests for tools/allocator_trial.py (GitHub issue #302)."""
from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TOOL_PATH = ROOT / "tools" / "allocator_trial.py"

SPEC = importlib.util.spec_from_file_location("allocator_trial_test", TOOL_PATH)
allocator_trial = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = allocator_trial
SPEC.loader.exec_module(allocator_trial)


def _bash_compare_report(
    scenario_metrics: dict[str, tuple[float, float | None]],
    *,
    execute_size: int | None = 1_000_000,
    revision: str = "abc123",
) -> dict:
    """Build a minimal report matching tools/bash_compare.py JSON schema."""
    results = []
    for key, (median_ms, max_rss_kb) in scenario_metrics.items():
        results.append(
            {
                "key": key,
                "group": "startup" if key == "startup" else "text",
                "label": key,
                "execute": {
                    "median_ms": median_ms,
                    "min_ms": median_ms * 0.95,
                    "max_rss_kb": max_rss_kb,
                    "median_instructions": 1000.0,
                    "median_ci_low_ms": median_ms * 0.97,
                    "median_ci_high_ms": median_ms * 1.03,
                },
            }
        )
    return {
        "metadata": {
            "source_revision": revision,
            "machine": "x86_64",
            "platform": "Linux-test",
            "instructions_backend": "none",
            "execute_sha256": "deadbeef",
        },
        "results": results,
        "sizes": {"execute": execute_size, "bash": 1_200_000},
    }


class MatrixAndSpecTests(unittest.TestCase):
    def test_target_triples_and_arch_normalization(self) -> None:
        self.assertEqual(allocator_trial.normalize_arch("x86_64"), "x86_64")
        self.assertEqual(allocator_trial.normalize_arch("amd64"), "x86_64")
        self.assertEqual(allocator_trial.normalize_arch("arm64"), "aarch64")
        self.assertEqual(allocator_trial.normalize_arch("AARCH64"), "aarch64")
        self.assertEqual(allocator_trial.target_triple("glibc", "x86_64"), "x86_64-unknown-linux-gnu")
        self.assertEqual(allocator_trial.target_triple("glibc", "aarch64"), "aarch64-unknown-linux-gnu")
        self.assertEqual(allocator_trial.target_triple("musl", "x86_64"), "x86_64-unknown-linux-musl")
        self.assertEqual(allocator_trial.target_triple("musl", "aarch64"), "aarch64-unknown-linux-musl")

        with self.assertRaises(ValueError):
            allocator_trial.normalize_arch("riscv64")
        with self.assertRaises(ValueError):
            allocator_trial.validate_libc("bionic")
        with self.assertRaises(ValueError):
            allocator_trial.validate_allocator("tcmalloc")

    def test_build_matrix_is_deterministic_and_complete(self) -> None:
        rows = allocator_trial.build_matrix(
            ["musl", "glibc"],
            ["aarch64", "x86_64"],
            ["jemalloc", "system", "mimalloc", "rpmalloc", "snmalloc"],
        )
        self.assertEqual(len(rows), 20)
        self.assertEqual(rows[0]["libc"], "glibc")
        self.assertEqual(rows[0]["arch"], "x86_64")
        self.assertEqual(rows[0]["allocator"], "system")
        self.assertEqual(rows[-1]["libc"], "musl")
        self.assertEqual(rows[-1]["arch"], "aarch64")
        self.assertEqual(rows[-1]["allocator"], "jemalloc")

    def test_parse_artifact_spec_variants(self) -> None:
        simple = allocator_trial.parse_artifact_spec("mimalloc=out/m.json", default_libc="musl", default_arch="x86_64")
        self.assertEqual((simple.libc, simple.arch, simple.allocator), ("musl", "x86_64", "mimalloc"))
        self.assertEqual(simple.path, Path("out/m.json"))

        with_libc = allocator_trial.parse_artifact_spec("musl:rpmalloc=out/r.json", default_arch="aarch64")
        self.assertEqual((with_libc.libc, with_libc.arch, with_libc.allocator), ("musl", "aarch64", "rpmalloc"))

        full = allocator_trial.parse_artifact_spec("glibc/arm64:snmalloc=out/s.json")
        self.assertEqual(full.target, "aarch64-unknown-linux-gnu")
        self.assertEqual(full.allocator, "snmalloc")

        for bad in ("missing-equals", "mimalloc=", ":mimalloc=a", "glibc/sparc:mimalloc=a", "unknown=a"):
            with self.assertRaises(ValueError, msg=bad):
                allocator_trial.parse_artifact_spec(bad)

    def test_default_scenarios_exist_in_bash_compare(self) -> None:
        known = set(allocator_trial.load_known_scenarios())
        self.assertTrue(set(allocator_trial.DEFAULT_SCENARIOS).issubset(known))
        self.assertIn(allocator_trial.DEFAULT_STARTUP_SCENARIO, known)


class CargoLockStatusTests(unittest.TestCase):
    def test_real_repo_cargo_lock_reports_no_locked_global_allocator(self) -> None:
        status = allocator_trial.check_cargo_lock_status(ROOT / "Cargo.lock")
        self.assertTrue(status["present"])
        self.assertFalse(status["offline_locked_ready"])
        self.assertEqual(status["locked_global_allocators"], {})
        self.assertIn("bumpalo", status["locked_arena_crates"])
        self.assertIn("not a drop-in", status["note"])

    def test_synthetic_cargo_lock_detects_candidate_crate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            lock = Path(tmp) / "Cargo.lock"
            lock.write_text(
                '[[package]]\nname = "mimalloc"\nversion = "0.1.43"\n\n'
                '[[package]]\nname = "libmimalloc-sys"\nversion = "0.1.39"\n\n'
                '[[package]]\nname = "bumpalo"\nversion = "3.20.3"\n',
                encoding="utf-8",
            )
            status = allocator_trial.check_cargo_lock_status(lock)
            self.assertTrue(status["offline_locked_ready"])
            self.assertTrue(status["candidates"]["mimalloc"]["locked"])
            self.assertEqual(status["candidates"]["mimalloc"]["versions"], ["0.1.43"])
            self.assertTrue(status["candidates"]["mimalloc"]["sys_locked"])
            self.assertFalse(status["candidates"]["rpmalloc"]["locked"])

    def test_missing_cargo_lock_degrades_gracefully(self) -> None:
        status = allocator_trial.check_cargo_lock_status(Path("/nonexistent/Cargo.lock"))
        self.assertFalse(status["present"])
        self.assertFalse(status["offline_locked_ready"])


class MetricsAndAcceptanceGateTests(unittest.TestCase):
    def test_extract_metrics_reads_rss_and_falls_back_to_file_size(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_bin = Path(tmp) / "execute"
            fake_bin.write_bytes(b"x" * 2048)
            report = _bash_compare_report(
                {"startup": (5.0, 3000.0), "json_get": (20.0, 8500.0)},
                execute_size=None,
            )
            metrics = allocator_trial.extract_metrics(report, binary_path=fake_bin)
            self.assertEqual(metrics["startup_ms"], 5.0)
            self.assertEqual(metrics["startup_rss_kb"], 3000.0)
            self.assertEqual(metrics["peak_rss_kb"], 8500.0)
            self.assertEqual(metrics["binary_size_bytes"], 2048)

    def test_candidate_adopts_when_faster_within_all_budgets(self) -> None:
        base = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (10.0, 3000.0), "json_get": (20.0, 6000.0)}, execute_size=1_000_000)
        )
        cand = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (9.0, 3100.0), "json_get": (18.0, 6300.0)}, execute_size=1_080_000)
        )
        comp = allocator_trial.compare_allocator_to_system(
            base, cand, allocator="mimalloc", libc="musl", arch="x86_64", budgets=allocator_trial.GateBudgets()
        )
        self.assertEqual(comp["decision"], "adopt")
        self.assertTrue(comp["passed"])
        self.assertAlmostEqual(comp["geomean_speedup_pct"], 10.0, places=5)
        self.assertAlmostEqual(comp["startup_rss_delta_pct"], (100.0 / 3000.0) * 100.0, places=5)
        self.assertAlmostEqual(comp["size_delta_pct"], 8.0, places=5)

    def test_candidate_rejected_on_each_gate_violation(self) -> None:
        budgets = allocator_trial.GateBudgets(
            min_speedup_pct=5.0,
            max_startup_rss_growth_pct=5.0,
            max_peak_rss_growth_pct=10.0,
            max_size_growth_pct=10.0,
            max_scenario_regression_pct=5.0,
        )
        base = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (10.0, 3000.0), "json_get": (20.0, 6000.0)}, execute_size=1_000_000)
        )

        # Not fast enough.
        slow = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (9.8, 3000.0), "json_get": (19.6, 6000.0)}, execute_size=1_000_000)
        )
        res = allocator_trial.compare_allocator_to_system(base, slow, allocator="rpmalloc", libc="glibc", arch="x86_64", budgets=budgets)
        self.assertEqual(res["decision"], "keep-system")
        self.assertEqual(res["failed_checks"], ["time_win"])

        # Startup RSS grew past budget.
        big_startup = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (8.0, 3300.0), "json_get": (16.0, 6000.0)}, execute_size=1_000_000)
        )
        res = allocator_trial.compare_allocator_to_system(base, big_startup, allocator="jemalloc", libc="glibc", arch="x86_64", budgets=budgets)
        self.assertEqual(res["decision"], "keep-system")
        self.assertEqual(res["failed_checks"], ["startup_rss_budget"])

        # Peak RSS grew past budget.
        big_peak = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (8.0, 3000.0), "json_get": (16.0, 7000.0)}, execute_size=1_000_000)
        )
        res = allocator_trial.compare_allocator_to_system(base, big_peak, allocator="jemalloc", libc="musl", arch="x86_64", budgets=budgets)
        self.assertEqual(res["decision"], "keep-system")
        self.assertEqual(res["failed_checks"], ["peak_rss_budget"])

        # Binary size grew past budget.
        big_bin = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (8.0, 3000.0), "json_get": (16.0, 6000.0)}, execute_size=1_200_000)
        )
        res = allocator_trial.compare_allocator_to_system(base, big_bin, allocator="snmalloc", libc="musl", arch="aarch64", budgets=budgets)
        self.assertEqual(res["decision"], "keep-system")
        self.assertEqual(res["failed_checks"], ["binary_size_budget"])

        # Single-scenario regression past budget despite geomean win.
        regressed = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (11.0, 3000.0), "json_get": (12.0, 6000.0)}, execute_size=1_000_000)
        )
        res = allocator_trial.compare_allocator_to_system(base, regressed, allocator="mimalloc", libc="glibc", arch="aarch64", budgets=budgets)
        self.assertEqual(res["decision"], "keep-system")
        self.assertEqual(res["failed_checks"], ["scenario_regression_budget"])
        self.assertEqual(res["worst_scenario_regression_key"], "startup")

    def test_exact_boundaries_pass_and_missing_rss_respects_require_rss(self) -> None:
        base = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (10.0, None), "json_get": (20.0, None)}, execute_size=1_000_000)
        )
        cand = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (9.5, None), "json_get": (19.0, None)}, execute_size=1_100_000)
        )
        relaxed = allocator_trial.compare_allocator_to_system(
            base, cand, allocator="mimalloc", libc="musl", arch="x86_64",
            budgets=allocator_trial.GateBudgets(require_rss=False),
        )
        self.assertEqual(relaxed["decision"], "adopt")
        self.assertEqual(
            [c["status"] for c in relaxed["checks"] if "rss" in c["name"]],
            ["unavailable", "unavailable"],
        )

        strict = allocator_trial.compare_allocator_to_system(
            base, cand, allocator="mimalloc", libc="musl", arch="x86_64",
            budgets=allocator_trial.GateBudgets(require_rss=True),
        )
        self.assertEqual(strict["decision"], "keep-system")
        self.assertEqual(set(strict["failed_checks"]), {"startup_rss_budget", "peak_rss_budget"})

    def test_select_target_winner_tie_breaks_deterministically(self) -> None:
        rows = [
            {"allocator": "rpmalloc", "decision": "adopt", "geomean_time_ratio": 0.90, "geomean_speedup_pct": 10.0, "size_delta_bytes": 50_000, "startup_rss_delta_kb": 100.0},
            {"allocator": "mimalloc", "decision": "adopt", "geomean_time_ratio": 0.90, "geomean_speedup_pct": 10.0, "size_delta_bytes": 20_000, "startup_rss_delta_kb": 150.0},
            {"allocator": "snmalloc", "decision": "keep-system", "geomean_time_ratio": 0.80, "geomean_speedup_pct": 20.0, "size_delta_bytes": 500_000, "startup_rss_delta_kb": 900.0},
        ]
        sel = allocator_trial.select_target_winner(rows)
        self.assertEqual(sel["winner"], "mimalloc")
        self.assertEqual(sel["decision"], "adopt")

        none_pass = allocator_trial.select_target_winner([rows[2]])
        self.assertEqual(none_pass["winner"], "system")
        self.assertEqual(none_pass["decision"], "keep-system")


class CliAndReportingTests(unittest.TestCase):
    def test_dry_run_emits_plan_json_and_markdown_without_running_runner(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            json_out = root / "dry.json"
            md_out = root / "dry.md"

            def boom(_cmd):
                raise AssertionError("dry-run must not invoke runner")

            with contextlib.redirect_stdout(io.StringIO()):
                rc = allocator_trial.main(
                    [
                        "--dry-run",
                        "--check",
                        "--runs", "5",
                        "--warmup", "1",
                        "--json-out", str(json_out),
                        "--markdown-out", str(md_out),
                    ],
                    runner=boom,
                )
            self.assertEqual(rc, 0)
            payload = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(payload["status"], "dry-run")
            self.assertEqual(payload["decision"], "keep-system")
            self.assertEqual(len(payload["matrix"]), 20)
            self.assertEqual(len(payload["planned_commands"]), 20)
            self.assertFalse(payload["cargo_lock_status"]["offline_locked_ready"])
            md = md_out.read_text(encoding="utf-8")
            self.assertIn("## Global Allocator Trial Report", md)
            self.assertIn("### Planned Build Matrix", md)
            self.assertIn("### Planned `bash_compare.py` Commands", md)

    def test_report_json_offline_adopt_and_keep_system(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sys_path = root / "sys.json"
            win_path = root / "win.json"
            lose_path = root / "lose.json"
            sys_path.write_text(json.dumps(_bash_compare_report({"startup": (10.0, 3000.0), "json_get": (20.0, 6000.0)}, execute_size=1_000_000)), encoding="utf-8")
            win_path.write_text(json.dumps(_bash_compare_report({"startup": (8.5, 3050.0), "json_get": (17.0, 6100.0)}, execute_size=1_050_000)), encoding="utf-8")
            lose_path.write_text(json.dumps(_bash_compare_report({"startup": (9.9, 3500.0), "json_get": (19.5, 7000.0)}, execute_size=1_300_000)), encoding="utf-8")

            out_json = root / "eval.json"
            out_md = root / "eval.md"
            with contextlib.redirect_stdout(io.StringIO()):
                rc = allocator_trial.main(
                    [
                        "--report-json", f"musl/x86_64:system={sys_path}",
                        "--report-json", f"musl/x86_64:mimalloc={win_path}",
                        "--report-json", f"musl/x86_64:jemalloc={lose_path}",
                        "--check",
                        "--json-out", str(out_json),
                        "--markdown-out", str(out_md),
                    ]
                )
            self.assertEqual(rc, 0)
            data = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(data["status"], "ok")
            self.assertEqual(data["decision"], "adopt")
            target = data["targets"]["x86_64-unknown-linux-musl"]
            self.assertEqual(target["selection"]["winner"], "mimalloc")
            md = out_md.read_text(encoding="utf-8")
            self.assertIn("### Candidate Comparison by Target", md)
            self.assertIn("### Per-Scenario Breakdown", md)
            self.assertIn("`jemalloc` rejected", md)

            # Without winning candidate: --check exits 0 (keep-system), --require-adopt exits 1.
            with contextlib.redirect_stdout(io.StringIO()):
                rc_keep = allocator_trial.main(
                    [
                        "--report-json", f"musl/x86_64:system={sys_path}",
                        "--report-json", f"musl/x86_64:jemalloc={lose_path}",
                        "--check",
                    ]
                )
            self.assertEqual(rc_keep, 0)
            with contextlib.redirect_stdout(io.StringIO()):
                rc_req = allocator_trial.main(
                    [
                        "--report-json", f"musl/x86_64:system={sys_path}",
                        "--report-json", f"musl/x86_64:jemalloc={lose_path}",
                        "--check",
                        "--require-adopt",
                    ]
                )
            self.assertEqual(rc_req, 1)

    def test_binary_mode_invokes_bash_compare_via_runner(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_sys = root / "execute-sys"
            bin_mi = root / "execute-mi"
            bin_sys.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            bin_mi.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            work_dir = root / "work"
            recorded_cmds: list[list[str]] = []

            def fake_runner(cmd):
                recorded_cmds.append(list(cmd))
                out_idx = cmd.index("--json-out") + 1
                out_path = Path(cmd[out_idx])
                if "mimalloc" in out_path.name:
                    payload = _bash_compare_report({"startup": (8.0, 3000.0)}, execute_size=1_020_000)
                else:
                    payload = _bash_compare_report({"startup": (10.0, 3000.0)}, execute_size=1_000_000)
                out_path.write_text(json.dumps(payload), encoding="utf-8")
                return 0

            with contextlib.redirect_stdout(io.StringIO()):
                rc = allocator_trial.main(
                    [
                        "--binary", f"glibc/x86_64:system={bin_sys}",
                        "--binary", f"glibc/x86_64:mimalloc={bin_mi}",
                        "--scenario", "startup",
                        "--runs", "3",
                        "--warmup", "0",
                        "--work-dir", str(work_dir),
                        "--format", "json",
                    ],
                    runner=fake_runner,
                )
            self.assertEqual(rc, 0)
            self.assertEqual(len(recorded_cmds), 2)
            self.assertTrue(all("bash_compare.py" in cmd[1] for cmd in recorded_cmds))
            self.assertTrue(all("--only" in cmd and "startup" in cmd for cmd in recorded_cmds))

    def test_missing_baseline_and_allow_missing_and_invalid_cli(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cand_json = root / "cand.json"
            cand_json.write_text(json.dumps(_bash_compare_report({"startup": (9.0, 3000.0)})), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                rc_no_base = allocator_trial.main(
                    ["--report-json", f"glibc/x86_64:mimalloc={cand_json}", "--check"]
                )
            self.assertEqual(rc_no_base, 1)

            skip_json = root / "skip.json"
            with contextlib.redirect_stdout(io.StringIO()):
                rc_skip = allocator_trial.main(
                    ["--binary", f"glibc/x86_64:system={root / 'missing'}", "--allow-missing", "--json-out", str(skip_json)]
                )
            self.assertEqual(rc_skip, 0)
            self.assertEqual(json.loads(skip_json.read_text(encoding="utf-8"))["status"], "skipped")

        proc_bad = subprocess.run(
            [sys.executable, str(TOOL_PATH), "--runs", "0"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc_bad.returncode, 2)

        proc_dry = subprocess.run(
            [sys.executable, str(TOOL_PATH), "--dry-run", "--format", "json"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc_dry.returncode, 0, proc_dry.stderr)
        self.assertEqual(json.loads(proc_dry.stdout)["status"], "dry-run")

    def test_unknown_scenario_and_duplicate_slot_rejected(self) -> None:
        proc_sc = subprocess.run(
            [sys.executable, str(TOOL_PATH), "--dry-run", "--scenario", "no_such_scenario"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc_sc.returncode, 2)

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "a.json"
            p.write_text(json.dumps(_bash_compare_report({"startup": (1.0, 100.0)})), encoding="utf-8")
            with contextlib.redirect_stderr(io.StringIO()):
                rc_dup = allocator_trial.main(
                    [
                        "--report-json", f"glibc/x86_64:system={p}",
                        "--report-json", f"glibc/x86_64:system={p}",
                    ]
                )
            self.assertEqual(rc_dup, 2)

    def test_render_markdown_is_deterministic(self) -> None:
        base = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (10.0, 3000.0), "json_get": (20.0, 6000.0)}, execute_size=1_000_000)
        )
        cand = allocator_trial.extract_metrics(
            _bash_compare_report({"startup": (9.0, 3050.0), "json_get": (18.0, 6100.0)}, execute_size=1_040_000)
        )
        comp = allocator_trial.compare_allocator_to_system(
            base, cand, allocator="mimalloc", libc="glibc", arch="x86_64", budgets=allocator_trial.GateBudgets()
        )
        report = {
            "schema_version": 1,
            "status": "ok",
            "decision": "adopt",
            "budgets": allocator_trial.GateBudgets().to_dict(),
            "cargo_lock_status": {"offline_locked_ready": False, "note": "none locked"},
            "targets": {
                "x86_64-unknown-linux-gnu": {
                    "libc": "glibc",
                    "arch": "x86_64",
                    "baseline": base,
                    "comparisons": [comp],
                    "selection": allocator_trial.select_target_winner([comp]),
                }
            },
            "notes": [],
        }
        self.assertEqual(
            allocator_trial.render_markdown_report(report),
            allocator_trial.render_markdown_report(report),
        )


if __name__ == "__main__":
    unittest.main()
