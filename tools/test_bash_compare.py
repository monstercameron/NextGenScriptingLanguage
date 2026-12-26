#!/usr/bin/env python3
"""Unit tests for tools/bash_compare.py bash/dash comparison, reporting, and CLI."""
from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import math
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("bash_compare_tools_test", ROOT / "tools" / "bash_compare.py")
bash_compare = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bash_compare)


def _row(
    key: str,
    group: str,
    label: str,
    bash_ms: float,
    execute_ms: float,
    *,
    dash_ms: float | None = None,
    bash_rss: float | None = 3000.0,
    dash_rss: float | None = 1800.0,
    execute_rss: float | None = 2500.0,
    bash_instr: float | None = 1000.0,
    dash_instr: float | None = 500.0,
    execute_instr: float | None = 400.0,
) -> dict:
    row = {
        "key": key,
        "group": group,
        "label": label,
        "bash": {
            "median_ms": bash_ms,
            "max_rss_kb": bash_rss,
            "median_instructions": bash_instr,
            "median_ci_low_ms": bash_ms * 0.95,
            "median_ci_high_ms": bash_ms * 1.05,
        },
        "execute": {
            "median_ms": execute_ms,
            "max_rss_kb": execute_rss,
            "median_instructions": execute_instr,
            "median_ci_low_ms": execute_ms * 0.95,
            "median_ci_high_ms": execute_ms * 1.05,
        },
    }
    if dash_ms is not None:
        row["dash"] = {
            "median_ms": dash_ms,
            "max_rss_kb": dash_rss,
            "median_instructions": dash_instr,
            "median_ci_low_ms": dash_ms * 0.95,
            "median_ci_high_ms": dash_ms * 1.05,
        }
    return row


class ScenarioInventoryTests(unittest.TestCase):
    def test_covers_startup_text_json_loops_and_structured_parsing_with_dash(self):
        keys = {scenario.key for scenario in bash_compare.SCENARIOS}
        required = {
            "startup",
            "builtin_loop",
            "arithmetic_loop",
            "text_upper",
            "text_replace",
            "read_10k_lines",
            "json_get",
            "json_filter_map",
            "jsonl_parse",
            "csv_parse",
        }
        self.assertTrue(required.issubset(keys), f"missing scenarios: {sorted(required - keys)}")
        self.assertEqual(len(keys), len(bash_compare.SCENARIOS))
        self.assertTrue(all(scenario.dash for scenario in bash_compare.SCENARIOS))
        self.assertEqual(
            {scenario.group for scenario in bash_compare.SCENARIOS},
            {"startup", "processes", "text", "files", "data"},
        )

    def test_new_scenario_oracles_match_bash_and_dash(self):
        bash = shutil.which("bash")
        if not bash:
            self.skipTest("bash is unavailable")
        dash = shutil.which("dash")
        target_keys = {"text_replace", "json_filter_map", "jsonl_parse", "arithmetic_loop"}
        with tempfile.TemporaryDirectory(prefix="bash-compare-new-oracles-") as tmp:
            root = Path(tmp)
            inputs = {}
            for name, make_input in bash_compare.INPUTS.items():
                inputs[name] = root / f"{name}.input"
                inputs[name].write_bytes(make_input())
            for scenario in bash_compare.SCENARIOS:
                if scenario.key not in target_keys:
                    continue
                if any(not shutil.which(tool) for tool in scenario.requires):
                    continue
                stdin_path = inputs[scenario.stdin] if scenario.stdin else None
                expected = bash_compare.expected_output(scenario)
                shells = [("bash", [bash, "--norc", "--noprofile", "-c", scenario.bash])]
                if dash:
                    shells.append(("dash", [dash, "-c", scenario.dash_command or scenario.bash]))
                for name, command in shells:
                    _, status, stderr, output = bash_compare.run_once(
                        command, stdin_path, cwd=root, capture=True
                    )
                    self.assertEqual(status, 0, f"{name} {scenario.key} failed: {stderr}")
                    self.assertEqual(output, expected, f"{name} {scenario.key} output mismatch")


class RatioAndSummaryTests(unittest.TestCase):
    def test_ratio_and_geometric_mean_handle_edge_cases(self):
        self.assertAlmostEqual(bash_compare.ratio(2.0, 4.0), 0.5)
        self.assertEqual(bash_compare.ratio(0.0, 4.0), 0.0)
        self.assertIsNone(bash_compare.ratio(2.0, 0.0))
        self.assertIsNone(bash_compare.ratio(None, 4.0))
        self.assertIsNone(bash_compare.ratio(2.0, None))
        self.assertIsNone(bash_compare.ratio(-1.0, 4.0))
        self.assertIsNone(bash_compare.ratio(math.inf, 4.0))
        self.assertAlmostEqual(bash_compare.geometric_mean([0.5, 2.0]), 1.0)
        self.assertAlmostEqual(bash_compare.geometric_mean([1.0, 4.0]), 2.0)
        self.assertIsNone(bash_compare.geometric_mean([0.0, -2.0, None]))
        self.assertEqual(bash_compare.format_ratio(None), "-")
        self.assertEqual(bash_compare.format_ratio(1.234), "1.23x")

    def test_row_comparison_and_summary_metrics(self):
        rows = [
            _row("startup", "startup", "startup (no work)", 4.0, 2.0, dash_ms=1.0),
            _row("json_get", "data", "json lookup", 10.0, 5.0, dash_ms=10.0),
            _row("csv_parse", "data", "csv parse", 8.0, 8.0, dash_ms=4.0),
        ]
        comp_startup = bash_compare.row_comparison(rows[0])
        self.assertAlmostEqual(comp_startup["execute_over_bash"], 0.5)
        self.assertAlmostEqual(comp_startup["bash_speedup"], 2.0)
        self.assertEqual(comp_startup["vs_bash"], "win")
        self.assertAlmostEqual(comp_startup["execute_over_dash"], 2.0)
        self.assertAlmostEqual(comp_startup["dash_speedup"], 0.5)
        self.assertEqual(comp_startup["vs_dash"], "loss")
        self.assertAlmostEqual(comp_startup["rss_execute_over_bash"], 2500.0 / 3000.0)
        self.assertAlmostEqual(comp_startup["rss_execute_over_dash"], 2500.0 / 1800.0)
        self.assertAlmostEqual(comp_startup["instr_execute_over_bash"], 0.4)
        self.assertAlmostEqual(comp_startup["instr_execute_over_dash"], 0.8)

        summary = bash_compare.summarize_results(rows)
        overall = summary["overall"]
        self.assertEqual(overall["scenarios"], 3)
        self.assertEqual(overall["dash_scenarios"], 3)
        self.assertEqual(overall["vs_bash"]["win"], 2)
        self.assertEqual(overall["vs_bash"]["loss"], 0)
        self.assertEqual(overall["vs_bash"]["tie"], 1)
        self.assertEqual(overall["vs_dash"]["win"], 1)
        self.assertEqual(overall["vs_dash"]["loss"], 2)
        self.assertEqual(overall["vs_dash"]["tie"], 0)
        self.assertAlmostEqual(
            overall["vs_bash"]["geomean_execute_over_bash"],
            (0.5 * 0.5 * 1.0) ** (1.0 / 3.0),
        )
        self.assertAlmostEqual(
            overall["vs_dash"]["geomean_speedup"],
            (0.5 * 2.0 * 0.5) ** (1.0 / 3.0),
        )
        self.assertEqual(list(summary["by_group"].keys()), ["startup", "data"])

    def test_render_and_build_report_are_deterministic(self):
        row_a = _row("startup", "startup", "startup", 4.0, 2.0, dash_ms=1.0)
        row_b = _row("csv_parse", "data", "csv parse", 10.0, 5.0, dash_ms=5.0)
        row_c = _row("arithmetic_loop", "processes", "sum loop", 8.0, 4.0, dash_ms=2.0)
        sizes = {"dash": 120_000, "bash": 1_400_000, "execute": 900_000}

        table_one = bash_compare.render([row_b, row_a, row_c], sizes)
        table_two = bash_compare.render([row_c, row_b, row_a], dict(reversed(list(sizes.items()))))
        self.assertEqual(table_one, table_two)
        for header in (
            "execute/bash",
            "bash speedup",
            "execute/dash",
            "dash speedup",
            "dash KiB",
            "dash instr",
            "execute instr",
            "95% CI",
            "geomean bash speedup",
            "geomean dash speedup",
        ):
            self.assertIn(header, table_one)
        self.assertLess(table_one.index("startup"), table_one.index("sum loop"))
        self.assertLess(table_one.index("sum loop"), table_one.index("csv parse"))

        meta = {
            "source_revision": "abc123",
            "platform": "Linux-test",
            "machine": "x86_64",
            "manifest_dir": "manifests",
        }
        report_one = bash_compare.build_report(meta, [row_b, row_a, row_c], sizes)
        report_two = bash_compare.build_report(meta, [row_c, row_b, row_a], sizes)
        self.assertEqual(json.dumps(report_one, indent=2), json.dumps(report_two, indent=2))
        self.assertEqual(list(report_one["sizes"].keys()), ["execute", "bash", "dash"])
        self.assertEqual(report_one["losses"], [])
        self.assertEqual(
            report_one["losses_vs_dash"],
            ["startup", "arithmetic_loop", "startup_rss", "arithmetic_loop_rss", "csv_parse_rss", "binary_size"],
        )

    def test_losses_vs_rejects_invalid_baseline(self):
        with self.assertRaises(ValueError):
            bash_compare.losses_vs([], {}, baseline="zsh")


class CliOutputAndFlagsTests(unittest.TestCase):
    def test_cli_writes_json_and_markdown_and_enforces_dash_win(self):
        with tempfile.TemporaryDirectory(prefix="bash-compare-cli-") as tmp:
            root = Path(tmp)
            fake_bin = root / "execute"
            fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake_bin.chmod(0o755)
            json_out = root / "out" / "report.json"
            md_out = root / "out" / "report.md"

            def fake_run_once(command, stdin_path, cwd=None, capture=False, deadline=None):
                exe = Path(command[0]).name
                if exe == "bash":
                    ms = 10.0
                elif exe == "dash":
                    ms = 1.0
                else:
                    ms = 4.0
                return ms, 0, "", b"" if capture else None

            stdout = io.StringIO()
            with (
                patch.object(bash_compare, "run_once", side_effect=fake_run_once),
                patch.object(bash_compare, "peak_rss_kb", return_value=2048.0),
                patch.object(bash_compare, "binary_size", side_effect=lambda p: {"execute": 500, "bash": 600, "dash": 100}[Path(p).name]),
                contextlib.redirect_stdout(stdout),
            ):
                code = bash_compare.main(
                    [
                        str(fake_bin),
                        "--bash",
                        "/bin/bash",
                        "--dash",
                        "/bin/dash",
                        "--only",
                        "startup",
                        "--runs",
                        "3",
                        "--warmup",
                        "0",
                        "--instructions-backend",
                        "none",
                        "--source-revision",
                        "deadbeef",
                        "--json-out",
                        str(json_out),
                        "--md-out",
                        str(md_out),
                        "--require-win",
                    ]
                )
            self.assertEqual(code, 0)
            report = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(report["metadata"]["source_revision"], "deadbeef")
            self.assertEqual(report["metadata"]["bash_binary"], "/bin/bash")
            self.assertEqual(report["metadata"]["dash_binary"], "/bin/dash")
            self.assertEqual(report["losses"], [])
            self.assertEqual(report["losses_vs_dash"], ["startup", "binary_size"])
            self.assertEqual(report["summary"]["overall"]["vs_bash"]["win"], 1)
            self.assertEqual(report["summary"]["overall"]["vs_dash"]["loss"], 1)
            self.assertAlmostEqual(report["results"][0]["comparison"]["bash_speedup"], 2.5)
            self.assertAlmostEqual(report["results"][0]["comparison"]["dash_speedup"], 0.25)
            md_text = md_out.read_text(encoding="utf-8")
            self.assertIn("## Execute vs bash and dash", md_text)
            self.assertIn("startup (no work)", md_text)
            self.assertIn("execute loses: nothing", stdout.getvalue())
            self.assertIn("execute loses vs dash: startup, binary_size", stdout.getvalue())

            stdout_fail = io.StringIO()
            with (
                patch.object(bash_compare, "run_once", side_effect=fake_run_once),
                patch.object(bash_compare, "peak_rss_kb", return_value=2048.0),
                patch.object(bash_compare, "binary_size", side_effect=lambda p: {"execute": 500, "bash": 600, "dash": 100}[Path(p).name]),
                contextlib.redirect_stdout(stdout_fail),
            ):
                dash_code = bash_compare.main(
                    [
                        str(fake_bin),
                        "--bash",
                        "/bin/bash",
                        "--dash",
                        "/bin/dash",
                        "--only",
                        "startup",
                        "--runs",
                        "3",
                        "--warmup",
                        "0",
                        "--instructions-backend",
                        "none",
                        "--require-dash-win",
                    ]
                )
            self.assertEqual(dash_code, 1)


if __name__ == "__main__":
    unittest.main()
