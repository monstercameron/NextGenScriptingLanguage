#!/usr/bin/env python3
"""Unit tests for issue #288 (Linux PGO training driver and CI workflow)."""

from __future__ import annotations

import contextlib
import io
import json
import pathlib
import re
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORKFLOW_PATH = ROOT / ".github" / "workflows" / "codegen-experiments.yml"
TOOL_PATH = ROOT / "tools" / "pgo_train.py"

sys.path.insert(0, str(ROOT / "tools"))
import pgo_train  # noqa: E402

PINNED_ACTION_RE = re.compile(
    r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)?@[0-9a-f]{40}$"
)
EXPECTED_ACTION_SHAS = {
    "actions/checkout": "3d3c42e5aac5ba805825da76410c181273ba90b1",
    "dtolnay/rust-toolchain": "686976e191b89faba57d3206551f0f330d8cb249",
    "Swatinem/rust-cache": "d1527c8f67ef9af357290475d4af4b0fab8f12e0",
    "actions/upload-artifact": "cf430e030ddbb5b0abf93d22962f4752f3646cd9",
}


def _load_workflow_yaml(path: pathlib.Path) -> dict:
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
    if result.returncode == 0:
        return json.loads(result.stdout)
    import yaml  # type: ignore

    return yaml.safe_load(path.read_text(encoding="utf-8"))


def _make_fake_exec(directory: pathlib.Path, name: str) -> pathlib.Path:
    path = directory / name
    path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR)
    return path


def _bash_compare_payload(
    latencies: dict[str, float],
    execute_bytes: int,
    instructions: dict[str, int | None] | None = None,
) -> dict:
    instr_map = instructions or {}
    return {
        "results": [
            {
                "key": key,
                "execute": {
                    "median_ms": value,
                    "median_instructions": instr_map.get(key),
                },
            }
            for key, value in latencies.items()
        ],
        "sizes": {"execute": execute_bytes},
    }


class WorkloadAndCommandPlanTests(unittest.TestCase):
    def test_default_training_scenarios_cover_all_issue_288_categories(self) -> None:
        selected = pgo_train.select_training_scenarios()
        self.assertEqual(
            selected,
            ["startup", "builtin_loop", "spawn_loop", "text_upper", "json_get", "pipeline_5"],
        )
        for scenario in selected:
            self.assertIn(scenario, pgo_train.KNOWN_SCENARIOS)

    def test_category_expansion_and_deduplication(self) -> None:
        selected = pgo_train.select_training_scenarios(
            ["startup", "json_get"],
            categories=["startup", "pipe"],
        )
        self.assertEqual(
            selected,
            ["startup", "checkpoint_resume", "pipeline_5", "pipe_100mb", "find_xargs", "capture_1mb", "json_get"],
        )

    def test_select_training_scenarios_rejects_invalid_inputs(self) -> None:
        with self.assertRaises(ValueError):
            pgo_train.select_training_scenarios(["nonexistent_scenario"])
        with self.assertRaises(ValueError):
            pgo_train.select_training_scenarios([""])
        with self.assertRaises(ValueError):
            pgo_train.select_training_scenarios(categories=["unknown_category"])

    def test_profdata_merge_command_construction(self) -> None:
        cmd = pgo_train.build_profdata_merge_command(
            ["/tmp/pgo-data"],
            "/tmp/execute.profdata",
            llvm_profdata_binary="/usr/bin/llvm-profdata",
        )
        self.assertEqual(
            cmd,
            ["/usr/bin/llvm-profdata", "merge", "-o", "/tmp/execute.profdata", "/tmp/pgo-data"],
        )

        sparse_cmd = pgo_train.build_profdata_merge_command(
            ["a.profraw", "b.profraw"],
            "out.profdata",
            sparse=True,
        )
        self.assertEqual(
            sparse_cmd,
            ["llvm-profdata", "merge", "-sparse", "-o", "out.profdata", "a.profraw", "b.profraw"],
        )

        with self.assertRaises(ValueError):
            pgo_train.build_profdata_merge_command([], "out.profdata")

    def test_rustflags_builders_and_validation(self) -> None:
        gen = pgo_train.build_pgo_generate_rustflags(
            "/tmp/pgo-data",
            extra_rustflags="-C target-cpu=x86-64-v3",
        )
        self.assertIn("-Cprofile-generate=", gen)
        self.assertIn("-C target-cpu=x86-64-v3", gen)

        use = pgo_train.build_pgo_use_rustflags(
            "/tmp/execute.profdata",
            warn_missing_function=True,
            extra_rustflags="-C target-cpu=x86-64-v3",
        )
        self.assertIn("-Cprofile-use=", use)
        self.assertIn("-Cllvm-args=-pgo-warn-missing-function", use)
        self.assertIn("-C target-cpu=x86-64-v3", use)

        use_quiet = pgo_train.build_pgo_use_rustflags(
            "/tmp/execute.profdata",
            warn_missing_function=False,
        )
        self.assertNotIn("pgo-warn-missing-function", use_quiet)

        with self.assertRaises(ValueError):
            pgo_train.build_pgo_generate_rustflags("/tmp/pgo", profile_generate_flag="-Copt-level=3")
        with self.assertRaises(ValueError):
            pgo_train.build_pgo_use_rustflags("/tmp/p.profdata", profile_use_flag="-Copt-level=3")

    def test_build_execution_plan_orders_all_stages(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            paths = pgo_train.resolve_paths(
                root / "target",
                manifest_dir=root / "manifests",
                examples_dir=root / "examples",
            )
            plan = pgo_train.build_execution_plan(
                paths,
                tools={"cargo": "/usr/bin/cargo", "llvm-profdata": "/usr/bin/llvm-profdata", "size": "/usr/bin/size", "perf": "/usr/bin/perf"},
                training_scenarios=pgo_train.DEFAULT_TRAINING_SCENARIOS,
                compare_scenarios=pgo_train.DEFAULT_COMPARE_SCENARIOS,
                training_runs=5,
                compare_runs=7,
                warmup=1,
            )
            step_ids = [step["id"] for step in plan["steps"]]
            self.assertEqual(
                step_ids,
                [
                    "build_baseline",
                    "measure_baseline_size",
                    "measure_baseline_bench",
                    "measure_baseline_perf",
                    "build_instrumented",
                    "train_bash_compare",
                    "train_examples_check",
                    "train_json_sample",
                    "merge_profiles",
                    "build_pgo",
                    "measure_pgo_size",
                    "measure_pgo_bench",
                    "verify_pgo_examples",
                    "measure_paired_latency",
                    "measure_pgo_perf",
                ],
            )
            by_id = {step["id"]: step for step in plan["steps"]}
            self.assertIn("-Cprofile-generate=", by_id["build_instrumented"]["env"]["RUSTFLAGS"])
            self.assertIn("-Cprofile-use=", by_id["build_pgo"]["env"]["RUSTFLAGS"])
            self.assertIn("LLVM_PROFILE_FILE", by_id["train_bash_compare"]["env"])
            self.assertEqual(by_id["merge_profiles"]["command"][:3], ["/usr/bin/llvm-profdata", "merge", "-o"])
            self.assertEqual(by_id["measure_baseline_size"]["command"][:2], ["/usr/bin/size", "-A"])

    def test_detect_tools_and_missing_required(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = pathlib.Path(tmp)
            _make_fake_exec(bin_dir, "cargo")
            _make_fake_exec(bin_dir, "size")
            tools = pgo_train.detect_tools(path_env=str(bin_dir), extra_dirs=[])
            self.assertIsNotNone(tools["cargo"])
            self.assertIsNotNone(tools["size"])
            self.assertIsNone(tools["llvm-profdata"])
            self.assertIsNone(tools["perf"])
            self.assertEqual(pgo_train.missing_required_tools(tools), ["llvm-profdata"])


class ParserMetricsAndGateTests(unittest.TestCase):
    def test_parse_size_a_text_and_section_deltas(self) -> None:
        base_text = """\
target/execute-pgo-baseline  :
section              size        addr
.text             6000000        4096
.rodata           1200000     6004096
.data               40000     7204096
.bss                12000     7244096
Total             7252000
"""
        cand_text = """\
target/execute-pgo  :
section              size        addr
.text             6300000        4096
.rodata           1188000     6304096
.data               40000     7492096
.bss                12000     7532096
Total             7540000
"""
        base = pgo_train.parse_size_a_text(base_text)
        cand = pgo_train.parse_size_a_text(cand_text)
        self.assertEqual(base["text_bytes"], 6_000_000)
        self.assertEqual(base["total_bytes"], 7_252_000)
        deltas = pgo_train.compare_size_sections(base, cand)
        assert deltas is not None
        self.assertEqual(deltas[".text"]["delta_bytes"], 300_000)
        self.assertAlmostEqual(deltas[".text"]["delta_pct"], 5.0)
        self.assertEqual(deltas[".rodata"]["delta_bytes"], -12_000)
        self.assertAlmostEqual(deltas[".rodata"]["delta_pct"], -1.0)
        self.assertEqual(deltas[".data"]["delta_bytes"], 0)

    def test_parse_perf_stat_csv_and_compare_counters(self) -> None:
        base_csv = """\
# started on Mon Dec 26 2026
1200,,page-faults,1000000,100.00,,
50000000,,instructions:u,1000000,100.00,,
<not supported>,,icache-misses,0,0.00,,
"""
        cand_csv = """\
1140,,page-faults,1000000,100.00,,
45000000,,instructions:u,1000000,100.00,,
<not counted>,,icache-misses,0,0.00,,
"""
        base_perf = pgo_train.parse_perf_stat_csv(base_csv)
        cand_perf = pgo_train.parse_perf_stat_csv(cand_csv)
        self.assertEqual(base_perf["status"], "ok")
        self.assertEqual(base_perf["counters"]["page-faults"], 1200)
        self.assertIsNone(base_perf["counters"]["icache-misses"])
        self.assertEqual(base_perf["unavailable_events"], ["icache-misses"])

        comp = pgo_train.compare_perf_counters(base_perf, cand_perf)
        assert comp is not None
        self.assertEqual(comp["events"]["page-faults"]["delta"], -60)
        self.assertAlmostEqual(comp["events"]["page-faults"]["delta_pct"], -5.0)
        self.assertAlmostEqual(comp["events"]["instructions:u"]["delta_pct"], -10.0)
        self.assertIsNone(comp["events"]["icache-misses"]["delta"])

    def test_compare_results_prefers_paired_deltas_and_computes_geomean(self) -> None:
        comp = pgo_train.compare_results(
            {"startup": 100.0, "json_get": 200.0},
            {"startup": 98.0, "json_get": 180.0},
            1_000_000,
            1_050_000,
            paired_deltas_pct={"startup": -10.0},
            baseline_instructions={"startup": 10_000_000, "json_get": 40_000_000},
            candidate_instructions={"startup": 9_000_000, "json_get": 36_000_000},
        )
        lat = comp["latency"]
        self.assertEqual(lat["scenario_count"], 2)
        self.assertEqual(lat["scenarios"]["startup"]["source"], "paired")
        self.assertAlmostEqual(lat["scenarios"]["startup"]["effective_speedup_pct"], 10.0)
        self.assertEqual(lat["scenarios"]["json_get"]["source"], "median")
        self.assertAlmostEqual(lat["scenarios"]["json_get"]["effective_speedup_pct"], 10.0)
        self.assertAlmostEqual(lat["median_speedup_pct"], 10.0)
        self.assertAlmostEqual(lat["scenarios"]["startup"]["instructions_delta_pct"], -10.0)
        self.assertAlmostEqual(comp["size"]["delta_pct"], 5.0)
        self.assertAlmostEqual(lat["geomean_speedup_ratio"], 1.111111, places=5)

    def test_evaluate_gates_boundaries_and_regressions(self) -> None:
        good = pgo_train.compare_results(
            {"startup": 100.0, "text_upper": 200.0},
            {"startup": 95.0, "text_upper": 190.0},
            1_000_000,
            1_100_000,
        )
        adopt = pgo_train.evaluate_gates(
            good,
            min_speedup_pct=5.0,
            max_size_growth_pct=10.0,
            max_scenario_regression_pct=0.0,
            require_profraw=True,
            profraw_count=3,
        )
        self.assertTrue(adopt["passed"])
        self.assertEqual(adopt["decision"], "adopt")

        # Mixed: median speedup passes, but one scenario regressed beyond limit and size grew too much.
        mixed = pgo_train.compare_results(
            {"startup": 100.0, "text_upper": 100.0, "json_get": 100.0},
            {"startup": 90.0, "text_upper": 92.0, "json_get": 108.0},
            1_000_000,
            1_120_000,
        )
        reject = pgo_train.evaluate_gates(
            mixed,
            min_speedup_pct=5.0,
            max_size_growth_pct=10.0,
            max_scenario_regression_pct=5.0,
            require_profraw=True,
            profraw_count=2,
        )
        self.assertFalse(reject["passed"])
        self.assertEqual(reject["decision"], "reject")
        self.assertEqual(
            set(reject["failed_checks"]),
            {"max_size_growth", "max_scenario_regression:json_get"},
        )

        # No profraw fails gate.
        no_profraw = pgo_train.evaluate_gates(good, require_profraw=True, profraw_count=0)
        self.assertFalse(no_profraw["passed"])
        self.assertIn("profraw_collected", no_profraw["failed_checks"])

        # Empty overlap is inconclusive.
        empty = pgo_train.compare_results({"startup": 10.0}, {"json_get": 9.0}, 100, 100)
        inc = pgo_train.evaluate_gates(empty)
        self.assertFalse(inc["passed"])
        self.assertEqual(inc["decision"], "inconclusive")

        # No thresholds -> informational.
        info = pgo_train.evaluate_gates(good)
        self.assertTrue(info["passed"])
        self.assertEqual(info["decision"], "informational")

    def test_extract_bash_compare_and_paired_reports(self) -> None:
        raw = _bash_compare_payload({"startup": 12.5, "text_upper": 44.0}, 9_100_000, {"startup": 1234})
        lat, size_b, instr = pgo_train.extract_bash_compare_report(raw)
        self.assertEqual(lat, {"startup": 12.5, "text_upper": 44.0})
        self.assertEqual(size_b, 9_100_000)
        self.assertEqual(instr, {"startup": 1234, "text_upper": None})

        paired_raw = {
            "results": {
                "startup": {
                    "baseline_median_ms": 12.5,
                    "candidate_median_ms": 11.2,
                    "paired_delta_pct_median": -10.4,
                }
            }
        }
        p_b, p_c, p_d = pgo_train.extract_paired_latency_report(paired_raw)
        self.assertEqual(p_b, {"startup": 12.5})
        self.assertEqual(p_c, {"startup": 11.2})
        self.assertEqual(p_d, {"startup": -10.4})


class CliTests(unittest.TestCase):
    def test_dry_run_emits_plan_json_and_markdown_without_executing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            json_out = root / "plan.json"
            md_out = root / "plan.md"

            def exploding_runner(*_args, **_kwargs):
                raise AssertionError("dry-run must not execute commands")

            with contextlib.redirect_stdout(io.StringIO()):
                rc = pgo_train.main(
                    [
                        "--output-dir",
                        str(root / "target"),
                        "--manifest-dir",
                        str(root / "manifests"),
                        "--min-speedup-pct",
                        "5.0",
                        "--max-size-growth-pct",
                        "10.0",
                        "--dry-run",
                        "--json-out",
                        str(json_out),
                        "--markdown-out",
                        str(md_out),
                    ],
                    command_runner=exploding_runner,
                )
            self.assertEqual(rc, 0)
            payload = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(payload["status"], "dry-run")
            self.assertEqual(payload["decision"], "dry-run")
            self.assertEqual(payload["plan"]["training_scenarios"], list(pgo_train.DEFAULT_TRAINING_SCENARIOS))
            md = md_out.read_text(encoding="utf-8")
            self.assertIn("### Dry-Run Plan", md)
            self.assertIn("-Cprofile-generate", md)
            self.assertIn("-Cprofile-use", md)

    def test_missing_tools_skipped_and_strict_exit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            json_out = root / "skip.json"
            no_tools = lambda: {"cargo": None, "rustc": None, "llvm-profdata": None, "size": None, "perf": None}

            with contextlib.redirect_stdout(io.StringIO()):
                rc_skip = pgo_train.main(
                    ["--allow-missing-tools", "--json-out", str(json_out)],
                    tool_detector=no_tools,
                )
            self.assertEqual(rc_skip, 0)
            data = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(data["status"], "skipped")
            self.assertEqual(data["missing_tools"], ["cargo", "llvm-profdata"])

            with contextlib.redirect_stdout(io.StringIO()):
                rc_strict = pgo_train.main([], tool_detector=no_tools)
            self.assertEqual(rc_strict, 2)

    def test_full_pipeline_with_fake_runner_and_check_mode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            target_dir = root / "target"
            release_dir = target_dir / "release"
            release_dir.mkdir(parents=True)
            manifests = root / "manifests"
            manifests.mkdir()
            examples = root / "examples"
            examples.mkdir()
            (examples / "json-compact.program").write_text('use value "ok"\n', encoding="utf-8")

            # Real tiny executable for parity checks.
            fake_exe = release_dir / "execute"
            fake_exe.write_text("#!/bin/sh\necho ok\n", encoding="utf-8")
            fake_exe.chmod(fake_exe.stat().st_mode | stat.S_IXUSR)

            recorded: list[tuple[list[str], dict | None]] = []
            tools = {
                "cargo": "/usr/bin/cargo",
                "rustc": "/usr/bin/rustc",
                "llvm-profdata": "/usr/bin/llvm-profdata",
                "size": None,
                "perf": None,
            }

            def make_runner(pgo_ms: float, pgo_bytes: int):
                def fake_runner(cmd, env=None, cwd=None, input_text=None, capture=False):
                    recorded.append((list(cmd), dict(env) if env else None))
                    if cmd[0] == sys.executable and "bash_compare.py" in cmd[1]:
                        out_idx = cmd.index("--json-out") + 1
                        out_path = pathlib.Path(cmd[out_idx])
                        if out_path.name == "pgo-baseline.json":
                            payload = _bash_compare_payload({"startup": 100.0, "json_get": 200.0}, 1_000_000)
                        elif out_path.name == "pgo-training.json":
                            profraw = target_dir / "pgo-data" / "execute-1.profraw"
                            profraw.parent.mkdir(parents=True, exist_ok=True)
                            profraw.write_bytes(b"PROFRAW")
                            payload = _bash_compare_payload({"startup": 120.0, "json_get": 240.0}, 1_500_000)
                        else:
                            payload = _bash_compare_payload({"startup": pgo_ms, "json_get": pgo_ms * 2}, pgo_bytes)
                        out_path.write_text(json.dumps(payload), encoding="utf-8")
                    elif cmd[0] == sys.executable and "compare_latency.py" in cmd[1]:
                        out_idx = cmd.index("--json-out") + 1
                        out_path = pathlib.Path(cmd[out_idx])
                        delta = (pgo_ms - 100.0)
                        paired = {
                            "results": {
                                "startup": {
                                    "baseline_median_ms": 100.0,
                                    "candidate_median_ms": pgo_ms,
                                    "paired_delta_pct_median": delta,
                                }
                            }
                        }
                        out_path.write_text(json.dumps(paired), encoding="utf-8")
                    return subprocess.CompletedProcess(cmd, 0, "", "")

                return fake_runner

            json_out = root / "report.json"
            md_out = root / "report.md"
            with contextlib.redirect_stdout(io.StringIO()):
                rc_ok = pgo_train.main(
                    [
                        "--output-dir",
                        str(target_dir),
                        "--manifest-dir",
                        str(manifests),
                        "--examples-dir",
                        str(examples),
                        "--min-speedup-pct",
                        "5.0",
                        "--max-size-growth-pct",
                        "10.0",
                        "--max-scenario-regression-pct",
                        "0.0",
                        "--no-perf-stat",
                        "--check",
                        "--json-out",
                        str(json_out),
                        "--markdown-out",
                        str(md_out),
                    ],
                    tool_detector=lambda: tools,
                    command_runner=make_runner(92.0, 1_040_000),
                )
            self.assertEqual(rc_ok, 0)
            report = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(report["status"], "ok")
            self.assertEqual(report["decision"], "adopt")
            self.assertEqual(report["profraw_count"], 1)
            self.assertTrue(any(cmd[0] == "/usr/bin/llvm-profdata" and cmd[1] == "merge" for cmd, _ in recorded))
            self.assertTrue(any(env and "-Cprofile-generate=" in env.get("RUSTFLAGS", "") for _, env in recorded))
            self.assertTrue(any(env and "-Cprofile-use=" in env.get("RUSTFLAGS", "") for _, env in recorded))
            md = md_out.read_text(encoding="utf-8")
            self.assertIn("`ADOPT`", md)
            self.assertIn("### Gate Checks", md)

            # Failing --check exits 1.
            with contextlib.redirect_stdout(io.StringIO()):
                rc_fail = pgo_train.main(
                    [
                        "--output-dir",
                        str(target_dir),
                        "--manifest-dir",
                        str(manifests),
                        "--examples-dir",
                        str(examples),
                        "--min-speedup-pct",
                        "5.0",
                        "--max-size-growth-pct",
                        "10.0",
                        "--no-perf-stat",
                        "--check",
                    ],
                    tool_detector=lambda: tools,
                    command_runner=make_runner(99.0, 1_200_000),
                )
            self.assertEqual(rc_fail, 1)

    def test_subprocess_invalid_args_returns_2(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(TOOL_PATH), "--training-runs", "0"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 2)


class WorkflowValidationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflow = _load_workflow_yaml(WORKFLOW_PATH)

    def test_workflow_preserves_all_jobs_and_wires_pgo_train(self) -> None:
        self.assertEqual(self.workflow.get("permissions"), {"contents": "read"})
        jobs = self.workflow.get("jobs", {})
        for expected in (
            "static-pie",
            "cpu-tiers",
            "pgo",
            "bolt",
            "cpu-variants",
            "static-pie-cold-start",
        ):
            self.assertIn(expected, jobs)

        self.assertIs(jobs["bolt"].get("continue-on-error"), True)
        self.assertIs(jobs["cpu-variants"].get("continue-on-error"), True)
        self.assertIs(jobs["static-pie-cold-start"].get("continue-on-error"), True)

        pgo_steps = jobs["pgo"]["steps"]
        runs = "\n".join(step.get("run", "") for step in pgo_steps)
        self.assertIn("tools/pgo_train.py", runs)
        self.assertIn("--dry-run", runs)
        self.assertIn("-Cprofile-generate=", runs)
        self.assertIn("-Cprofile-use=", runs)
        self.assertIn("llvm-profdata merge", runs)
        self.assertIn("*.profraw", runs)
        self.assertIn("tools/bolt_profile.py evaluate", runs)
        self.assertIn("target/pgo-decision.json", runs)
        self.assertIn("GITHUB_STEP_SUMMARY", runs)

        upload_steps = [
            step for step in pgo_steps if str(step.get("uses", "")).startswith("actions/upload-artifact@")
        ]
        self.assertEqual(len(upload_steps), 1)
        self.assertEqual(upload_steps[0].get("if"), "always()")

    def test_all_uses_steps_pinned_to_known_40_char_shas(self) -> None:
        checked = 0
        for job_name, job in self.workflow["jobs"].items():
            for idx, step in enumerate(job.get("steps", [])):
                uses = step.get("uses")
                if uses is None:
                    continue
                checked += 1
                with self.subTest(job=job_name, step_index=idx, uses=uses):
                    self.assertRegex(uses, PINNED_ACTION_RE)
                    action, sha = uses.split("@", 1)
                    if action in EXPECTED_ACTION_SHAS:
                        self.assertEqual(sha, EXPECTED_ACTION_SHAS[action])
        self.assertGreaterEqual(checked, 20)


if __name__ == "__main__":
    unittest.main()
