#!/usr/bin/env python3
"""Regression checks for issue #289 (BOLT/PGO workflow and decision tool)."""

from __future__ import annotations

import json
import os
import pathlib
import re
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORKFLOW_PATH = ROOT / ".github" / "workflows" / "codegen-experiments.yml"
TOOL_PATH = ROOT / "tools" / "bolt_profile.py"

sys.path.insert(0, str(ROOT / "tools"))
import bolt_profile  # noqa: E402

PINNED_ACTION_RE = re.compile(
    r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)?@[0-9a-f]{40}$"
)


def _load_workflow_via_ruby(path: pathlib.Path) -> dict:
    script = (
        "require 'yaml'; require 'json'; "
        "data = YAML.safe_load(File.read(ARGV[0]), aliases: true); "
        "puts JSON.generate(data)"
    )
    result = subprocess.run(
        ["ruby", "-ryaml", "-e", script, str(path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise AssertionError(f"ruby -ryaml failed: {result.stderr or result.stdout}")
    return json.loads(result.stdout)


def _make_bash_compare_report(latencies: dict[str, float], execute_bytes: int) -> dict:
    return {
        "results": [
            {"key": key, "execute": {"median_ms": value}}
            for key, value in latencies.items()
        ],
        "sizes": {"execute": execute_bytes},
    }


def _make_fake_exec(directory: pathlib.Path, name: str) -> pathlib.Path:
    path = directory / name
    path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR)
    return path


class CodegenExperimentsWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.raw = WORKFLOW_PATH.read_text(encoding="utf-8")
        cls.workflow = _load_workflow_via_ruby(WORKFLOW_PATH)

    def test_yaml_parses_with_expected_jobs_and_permissions(self) -> None:
        self.assertEqual(self.workflow.get("permissions"), {"contents": "read"})
        jobs = self.workflow.get("jobs", {})
        for name in ("static-pie", "cpu-tiers", "pgo", "bolt"):
            self.assertIn(name, jobs)
        self.assertIs(jobs["bolt"].get("continue-on-error"), True)

    def test_every_uses_step_is_pinned_to_40_char_sha(self) -> None:
        checked = 0
        for job_name, job in self.workflow["jobs"].items():
            for idx, step in enumerate(job.get("steps", [])):
                uses = step.get("uses")
                if uses is None:
                    continue
                checked += 1
                with self.subTest(job=job_name, step_index=idx, uses=uses):
                    self.assertRegex(
                        uses,
                        PINNED_ACTION_RE,
                        f"action {uses!r} in {job_name} step {idx} must be pinned to a 40-char SHA",
                    )
        self.assertGreaterEqual(checked, 12)

    def test_bolt_job_uses_emit_relocs_and_hardened_profile_tool(self) -> None:
        steps = self.workflow["jobs"]["bolt"]["steps"]
        runs = "\n".join(step.get("run", "") for step in steps)
        self.assertIn("--emit-relocs", runs)
        self.assertIn("CARGO_PROFILE_RELEASE_DEBUG=true", runs)
        self.assertIn("tools/bolt_profile.py probe", runs)
        self.assertIn("tools/bolt_profile.py run", runs)
        self.assertIn("--min-speedup-pct 5.0", runs)
        self.assertIn("--max-size-growth-pct 10.0", runs)
        self.assertIn("--allow-missing-tools", runs)
        self.assertIn("target/bolt-decision.json", runs)
        self.assertIn("GITHUB_STEP_SUMMARY", runs)
        # Guard against the old relative perf.data / temp-cwd $PWD bugs.
        self.assertNotIn("perf record --append -o target/execute.perf.data", runs)
        self.assertNotIn('"$PWD/target/execute-unmodified"', runs)
        # Ensure parity verification checks both example syntax and output equivalence.
        self.assertIn("examples/*.program", runs)
        self.assertIn("diff -u", runs)

    def test_pgo_job_checks_profraw_and_emits_decision_report(self) -> None:
        steps = self.workflow["jobs"]["pgo"]["steps"]
        runs = "\n".join(step.get("run", "") for step in steps)
        self.assertIn("-Cprofile-generate=", runs)
        self.assertIn("-Cprofile-use=", runs)
        self.assertIn("llvm-profdata merge", runs)
        self.assertIn("*.profraw", runs)
        self.assertIn("tools/bolt_profile.py evaluate", runs)
        self.assertIn("target/pgo-decision.json", runs)


class BoltProfileToolTests(unittest.TestCase):
    def test_detect_tools_handles_missing_and_present_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = pathlib.Path(tmp)
            _make_fake_exec(bin_dir, "perf")
            _make_fake_exec(bin_dir, "size")
            tools = bolt_profile.detect_tools(path_env=str(bin_dir), extra_dirs=[])
            self.assertIsNotNone(tools["perf"])
            self.assertIsNotNone(tools["size"])
            self.assertIsNone(tools["perf2bolt"])
            self.assertIsNone(tools["llvm-bolt"])
            self.assertEqual(
                bolt_profile.missing_bolt_tools(tools),
                ["llvm-bolt", "perf2bolt"],
            )

    def test_write_profile_wrapper_bakes_absolute_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            wrapper = root / "bin" / "profile-execute"
            target = root / "execute-unmodified"
            perf_data = root / "data" / "execute.perf.data"
            target.write_text("", encoding="utf-8")

            out = bolt_profile.write_profile_wrapper(
                wrapper,
                "/usr/bin/perf",
                target,
                perf_data,
                use_lbr=True,
            )
            self.assertTrue(out.stat().st_mode & stat.S_IXUSR)
            text = out.read_text(encoding="utf-8")
            self.assertIn(str(target.resolve()), text)
            self.assertIn(str(perf_data.resolve()), text)
            self.assertIn("-j any,u", text)
            self.assertNotIn("$PWD", text)

            # No-LBR fallback omits branch-stack flag.
            bolt_profile.write_profile_wrapper(
                wrapper,
                "/usr/bin/perf",
                target,
                perf_data,
                use_lbr=False,
            )
            text_nl = wrapper.read_text(encoding="utf-8")
            self.assertNotIn("-j any,u", text_nl)
            self.assertIn(str(perf_data.resolve()), text_nl)

    def test_parse_size_a_text_extracts_sections(self) -> None:
        sample = """\
target/execute-unmodified  :
section              size        addr
.text             6090000        4096
.rodata           1200000     6100000
.data               40000     7300000
.bss                12000     7340000
Total             7342000
"""
        parsed = bolt_profile.parse_size_a_text(sample)
        self.assertEqual(parsed["text_bytes"], 6090000)
        self.assertEqual(parsed["rodata_bytes"], 1200000)
        self.assertEqual(parsed["data_bytes"], 40000)
        self.assertEqual(parsed["bss_bytes"], 12000)
        self.assertEqual(parsed["total_bytes"], 7342000)

    def test_evaluate_pair_threshold_boundaries(self) -> None:
        # Exactly 5.0% speedup and 0% size growth -> adopt.
        adopt_exact = bolt_profile.evaluate_pair(
            {"startup": 100.0, "json_get": 200.0},
            {"startup": 95.0, "json_get": 190.0},
            1_000_000,
            1_000_000,
        )
        self.assertEqual(adopt_exact["decision"], "adopt")
        self.assertTrue(adopt_exact["latency"]["meets_threshold"])
        self.assertTrue(adopt_exact["size"]["meets_threshold"])

        # Just under 5.0% speedup -> reject.
        reject_speed = bolt_profile.evaluate_pair(
            {"startup": 100.0},
            {"startup": 95.01},
            1_000_000,
            1_000_000,
        )
        self.assertEqual(reject_speed["decision"], "reject")
        self.assertFalse(reject_speed["latency"]["meets_threshold"])
        self.assertTrue(reject_speed["size"]["meets_threshold"])

        # Exactly 5.0% speedup and exactly 10.0% size growth -> adopt.
        adopt_size_edge = bolt_profile.evaluate_pair(
            {"startup": 100.0},
            {"startup": 95.0},
            1_000_000,
            1_100_000,
        )
        self.assertEqual(adopt_size_edge["decision"], "adopt")
        self.assertTrue(adopt_size_edge["size"]["meets_threshold"])

        # Strong speedup but > 10.0% size growth -> reject.
        reject_size = bolt_profile.evaluate_pair(
            {"startup": 100.0},
            {"startup": 85.0},
            1_000_000,
            1_100_001,
        )
        self.assertEqual(reject_size["decision"], "reject")
        self.assertTrue(reject_size["latency"]["meets_threshold"])
        self.assertFalse(reject_size["size"]["meets_threshold"])

        # Shrinkage always passes size gate.
        adopt_shrink = bolt_profile.evaluate_pair(
            {"startup": 100.0},
            {"startup": 90.0},
            1_000_000,
            950_000,
        )
        self.assertEqual(adopt_shrink["decision"], "adopt")
        self.assertLess(adopt_shrink["size"]["delta_pct"], 0.0)

        # Regression -> reject.
        reject_regression = bolt_profile.evaluate_pair(
            {"startup": 100.0},
            {"startup": 103.0},
            1_000_000,
            1_000_000,
        )
        self.assertEqual(reject_regression["decision"], "reject")
        self.assertLess(reject_regression["latency"]["median_speedup_pct"], 0.0)

    def test_evaluate_pair_prefers_paired_delta_and_handles_empty(self) -> None:
        # Raw medians show only 2% speedup, but paired delta shows -6.0% (+6.0% speedup).
        report = bolt_profile.evaluate_pair(
            {"startup": 100.0},
            {"startup": 98.0},
            1_000_000,
            1_050_000,
            paired_deltas_pct={"startup": -6.0},
        )
        self.assertEqual(report["decision"], "adopt")
        self.assertEqual(report["latency"]["scenarios"]["startup"]["source"], "paired")
        self.assertEqual(report["latency"]["median_speedup_pct"], 6.0)

        empty = bolt_profile.evaluate_pair(
            {"startup": 100.0},
            {"json_get": 90.0},
            1_000_000,
            1_000_000,
        )
        self.assertEqual(empty["decision"], "inconclusive")
        self.assertEqual(empty["latency"]["scenario_count"], 0)

    def test_evaluate_pair_rejects_invalid_inputs(self) -> None:
        with self.assertRaises(ValueError):
            bolt_profile.evaluate_pair({"a": 10.0}, {"a": 9.0}, 0, 100)
        with self.assertRaises(ValueError):
            bolt_profile.evaluate_pair({"a": 0.0}, {"a": 9.0}, 100, 100)
        with self.assertRaises(ValueError):
            bolt_profile.evaluate_pair({"a": 10.0}, {"a": 9.0}, 100, 100, min_speedup_pct=-1.0)
        with self.assertRaises(ValueError):
            bolt_profile.evaluate_pair({"a": 10.0}, {"a": 9.0}, 100, 100, max_size_growth_pct=-1.0)

    def test_cli_probe_and_evaluate_round_trip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            probe_out = root / "probe.json"
            probe_res = subprocess.run(
                [sys.executable, str(TOOL_PATH), "probe", "--json-out", str(probe_out)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(probe_res.returncode, 0, probe_res.stderr)
            probe_data = json.loads(probe_out.read_text(encoding="utf-8"))
            self.assertIn("missing_tools", probe_data)
            self.assertIn("tools", probe_data)

            baseline_json = root / "baseline.json"
            candidate_json = root / "candidate.json"
            decision_json = root / "decision.json"
            summary_md = root / "summary.md"

            baseline_json.write_text(
                json.dumps(_make_bash_compare_report({"startup": 10.0, "text_upper": 40.0}, 5_000_000)),
                encoding="utf-8",
            )
            candidate_json.write_text(
                json.dumps(_make_bash_compare_report({"startup": 9.2, "text_upper": 37.0}, 5_200_000)),
                encoding="utf-8",
            )
            adopt_res = subprocess.run(
                [
                    sys.executable,
                    str(TOOL_PATH),
                    "evaluate",
                    "--baseline-json",
                    str(baseline_json),
                    "--candidate-json",
                    str(candidate_json),
                    "--json-out",
                    str(decision_json),
                    "--summary-out",
                    str(summary_md),
                    "--require-adopt",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(adopt_res.returncode, 0, adopt_res.stderr + adopt_res.stdout)
            decision = json.loads(decision_json.read_text(encoding="utf-8"))
            self.assertEqual(decision["decision"], "adopt")
            summary_text = summary_md.read_text(encoding="utf-8")
            self.assertIn("`ADOPT`", summary_text)
            self.assertIn("startup", summary_text)

            # Now test reject with --require-adopt -> exit 1.
            candidate_json.write_text(
                json.dumps(_make_bash_compare_report({"startup": 9.9, "text_upper": 39.5}, 5_800_000)),
                encoding="utf-8",
            )
            reject_res = subprocess.run(
                [
                    sys.executable,
                    str(TOOL_PATH),
                    "evaluate",
                    "--baseline-json",
                    str(baseline_json),
                    "--candidate-json",
                    str(candidate_json),
                    "--json-out",
                    str(decision_json),
                    "--require-adopt",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(reject_res.returncode, 1)
            decision = json.loads(decision_json.read_text(encoding="utf-8"))
            self.assertEqual(decision["decision"], "reject")

    def test_cli_run_gracefully_skips_when_bolt_tools_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            fake_bin = root / "fake-execute"
            fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IXUSR)
            out_dir = root / "out"
            decision_json = out_dir / "bolt-decision.json"
            empty_path_dir = root / "empty-bin"
            empty_path_dir.mkdir()

            env = dict(os.environ)
            env["PATH"] = str(empty_path_dir)

            # Also bypass default /usr/lib/llvm-*/bin only if absent; in CI/local check skipped contract.
            res = subprocess.run(
                [
                    sys.executable,
                    str(TOOL_PATH),
                    "run",
                    "--binary",
                    str(fake_bin),
                    "--output-dir",
                    str(out_dir),
                    "--allow-missing-tools",
                    "--json-out",
                    str(decision_json),
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
            report = json.loads(decision_json.read_text(encoding="utf-8"))
            self.assertEqual(report["status"], "skipped")
            self.assertEqual(report["decision"], "skipped")
            self.assertIn("perf", report["missing_tools"])

            # Strict mode (without --allow-missing-tools) exits 2.
            strict_res = subprocess.run(
                [
                    sys.executable,
                    str(TOOL_PATH),
                    "run",
                    "--binary",
                    str(fake_bin),
                    "--output-dir",
                    str(out_dir),
                    "--json-out",
                    str(decision_json),
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(strict_res.returncode, 2)


if __name__ == "__main__":
    unittest.main()
