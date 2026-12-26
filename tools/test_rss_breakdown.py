#!/usr/bin/env python3
"""Unit tests for opt-in startup RSS breakdown via smaps_rollup and /proc/<pid>/stat."""
import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

TOOLS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOLS_DIR))

import check_latency  # noqa: E402
import compare_latency  # noqa: E402


SAMPLE_EXECUTE_SMAPS = """\
55a1b2c3d000-7ffde1234000 ---p 00000000 00:00 0 [rollup]
Rss:               5568 kB
Pss:               4120 kB
Pss_Anon:          2100 kB
Pss_File:          2020 kB
Pss_Shmem:            0 kB
Shared_Clean:      2400 kB
Shared_Dirty:         0 kB
Private_Clean:     1068 kB
Private_Dirty:     2100 kB
Referenced:        5568 kB
"""

SAMPLE_BASH_SMAPS = """\
55b000000000-7ffe00000000 ---p 00000000 00:00 0 [rollup]
Rss:               3448 kB
Pss:               2210 kB
Pss_Anon:           850 kB
Pss_File:          1360 kB
Pss_Shmem:            0 kB
Private_Clean:      998 kB
Private_Dirty:      850 kB
"""

SAMPLE_STAT_SIMPLE = (
    "1234 (execute) S 1 1234 1234 0 -1 4194304 420 0 3 0 1 0 0 0 20 0 1 0 "
    "100 2000000 1392 18446744073709551615"
)

SAMPLE_STAT_TRICKY_COMM = (
    "5678 (my (weird) proc) R 1 5678 5678 0 -1 4194304 195 12 1 0 0 0 0 0 20 0 1 0 "
    "100 1000000 862 18446744073709551615"
)


class SmapsRollupParserTests(unittest.TestCase):
    def test_parses_all_required_fields(self):
        parsed = check_latency.parse_smaps_rollup(SAMPLE_EXECUTE_SMAPS)
        self.assertEqual(
            parsed,
            {
                "Rss": 5568,
                "Pss": 4120,
                "Pss_Anon": 2100,
                "Pss_File": 2020,
                "Pss_Shmem": 0,
                "Private_Clean": 1068,
                "Private_Dirty": 2100,
            },
        )

    def test_missing_optional_fields_become_none(self):
        partial = "Rss: 3200 kB\nPss: 2400 kB\nPrivate_Dirty: 900 kB\n"
        parsed = check_latency.parse_smaps_rollup(partial)
        self.assertEqual(parsed["Rss"], 3200)
        self.assertEqual(parsed["Pss"], 2400)
        self.assertEqual(parsed["Private_Dirty"], 900)
        self.assertIsNone(parsed["Pss_Anon"])
        self.assertIsNone(parsed["Pss_File"])
        self.assertIsNone(parsed["Pss_Shmem"])
        self.assertIsNone(parsed["Private_Clean"])

    def test_empty_or_unrecognized_text_returns_none(self):
        self.assertIsNone(check_latency.parse_smaps_rollup(""))
        self.assertIsNone(check_latency.parse_smaps_rollup("Referenced: 100 kB\n"))
        self.assertIsNone(check_latency.parse_smaps_rollup("Rss: not-a-number kB\n"))


class ProcStatParserTests(unittest.TestCase):
    def test_parses_minflt_and_majflt(self):
        self.assertEqual(
            check_latency.parse_proc_stat_faults(SAMPLE_STAT_SIMPLE),
            {"minflt": 420, "majflt": 3},
        )

    def test_handles_spaces_and_parentheses_in_comm(self):
        self.assertEqual(
            check_latency.parse_proc_stat_faults(SAMPLE_STAT_TRICKY_COMM),
            {"minflt": 195, "majflt": 1},
        )

    def test_invalid_or_truncated_stat_returns_none(self):
        self.assertIsNone(check_latency.parse_proc_stat_faults(""))
        self.assertIsNone(check_latency.parse_proc_stat_faults("1234 no parens S 1 2 3"))
        self.assertIsNone(check_latency.parse_proc_stat_faults("1234 (cmd) S 1 2 3"))
        self.assertIsNone(
            check_latency.parse_proc_stat_faults(
                "1234 (cmd) S 1 2 3 4 5 6 notint 0 1 0"
            )
        )


class ReadProcFallbackTests(unittest.TestCase):
    def test_reads_both_files_from_proc_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            pid_dir = Path(tmp) / "42"
            pid_dir.mkdir()
            (pid_dir / "smaps_rollup").write_text(SAMPLE_EXECUTE_SMAPS, encoding="utf-8")
            (pid_dir / "stat").write_text(SAMPLE_STAT_SIMPLE, encoding="utf-8")
            data = check_latency.read_proc_rss_breakdown(42, proc_root=tmp)
        self.assertEqual(data["smaps_rollup_kb"]["Rss"], 5568)
        self.assertEqual(data["page_faults"], {"minflt": 420, "majflt": 3})

    def test_missing_proc_returns_none_gracefully(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assertIsNone(check_latency.read_proc_rss_breakdown(999999, proc_root=tmp))

    def test_partial_proc_preserves_available_section(self):
        with tempfile.TemporaryDirectory() as tmp:
            pid_dir = Path(tmp) / "77"
            pid_dir.mkdir()
            (pid_dir / "stat").write_text(SAMPLE_STAT_TRICKY_COMM, encoding="utf-8")
            data = check_latency.read_proc_rss_breakdown(77, proc_root=tmp)
        self.assertIsNone(data["smaps_rollup_kb"])
        self.assertEqual(data["page_faults"], {"minflt": 195, "majflt": 1})

    def test_measure_helpers_return_none_off_linux(self):
        with mock.patch.object(check_latency.sys, "platform", "darwin"):
            self.assertIsNone(check_latency.measure_process_rss_breakdown(["/bin/true"]))
            self.assertIsNone(check_latency.measure_bash_rss_breakdown("/bin/bash"))

    def test_measure_bash_rss_breakdown_parses_combined_output(self):
        fake_stdout = (
            SAMPLE_BASH_SMAPS
            + f"\n{check_latency._PROC_STAT_MARKER}\n"
            + SAMPLE_STAT_TRICKY_COMM
        )
        completed = mock.Mock(returncode=0, stdout=fake_stdout)
        with mock.patch.object(check_latency.sys, "platform", "linux"), mock.patch.object(
            check_latency.subprocess, "run", return_value=completed
        ):
            data = check_latency.measure_bash_rss_breakdown("/bin/bash")
        self.assertEqual(data["smaps_rollup_kb"]["Rss"], 3448)
        self.assertEqual(data["page_faults"], {"minflt": 195, "majflt": 1})

    def test_measure_bash_rss_breakdown_missing_bash_returns_none(self):
        with mock.patch.object(check_latency.sys, "platform", "linux"), mock.patch.object(
            check_latency.shutil, "which", return_value=None
        ):
            self.assertIsNone(check_latency.measure_bash_rss_breakdown())

    def test_measure_process_preserves_smaps_across_zombie_poll(self):
        fake_proc = mock.Mock(pid=4242, returncode=None)
        snapshots = [
            {
                "smaps_rollup_kb": check_latency.parse_smaps_rollup(SAMPLE_EXECUTE_SMAPS),
                "page_faults": {"minflt": 400, "majflt": 2},
            },
            {
                "smaps_rollup_kb": None,
                "page_faults": {"minflt": 420, "majflt": 3},
            },
        ]
        waits = [(0, 0, None), (4242, 0, None)]
        with mock.patch.object(check_latency.sys, "platform", "linux"), mock.patch.object(
            check_latency.subprocess, "Popen", return_value=fake_proc
        ), mock.patch.object(
            check_latency, "read_proc_rss_breakdown", side_effect=snapshots
        ), mock.patch.object(
            check_latency.os, "wait4", side_effect=waits
        ), mock.patch.object(
            check_latency.os, "waitstatus_to_exitcode", return_value=0
        ):
            data = check_latency.measure_process_rss_breakdown(["/nonexistent/execute"])
        self.assertEqual(data["smaps_rollup_kb"]["Rss"], 5568)
        self.assertEqual(data["page_faults"], {"minflt": 420, "majflt": 3})


class RssComparisonAndCliTests(unittest.TestCase):
    def _sample_execute(self):
        return {
            "smaps_rollup_kb": check_latency.parse_smaps_rollup(SAMPLE_EXECUTE_SMAPS),
            "page_faults": check_latency.parse_proc_stat_faults(SAMPLE_STAT_SIMPLE),
        }

    def _sample_bash(self):
        return {
            "smaps_rollup_kb": check_latency.parse_smaps_rollup(SAMPLE_BASH_SMAPS),
            "page_faults": check_latency.parse_proc_stat_faults(SAMPLE_STAT_TRICKY_COMM),
        }

    def test_compare_execute_vs_bash_math_and_ranking(self):
        comparison = check_latency.compare_rss_breakdowns(
            self._sample_execute(), self._sample_bash()
        )
        rss = comparison["smaps_rollup_kb"]["Rss"]
        self.assertEqual(rss["execute_kb"], 5568)
        self.assertEqual(rss["bash_kb"], 3448)
        self.assertEqual(rss["delta_kb"], 2120)
        self.assertAlmostEqual(rss["ratio"], 5568 / 3448, places=6)

        shmem = comparison["smaps_rollup_kb"]["Pss_Shmem"]
        self.assertEqual(shmem["delta_kb"], 0)
        self.assertIsNone(shmem["ratio"])  # division by zero guarded

        minflt = comparison["page_faults"]["minflt"]
        self.assertEqual(minflt["execute"], 420)
        self.assertEqual(minflt["bash"], 195)
        self.assertEqual(minflt["delta"], 225)
        self.assertAlmostEqual(minflt["ratio"], 420 / 195, places=6)

        self.assertEqual(
            comparison["top_contributors"],
            [
                {"field": "Pss_Anon", "delta_kb": 1250},
                {"field": "Pss_File", "delta_kb": 660},
                {"field": "Pss_Shmem", "delta_kb": 0},
            ],
        )

    def test_compare_handles_missing_sides_and_formats_cleanly(self):
        comparison = check_latency.compare_rss_breakdowns(None, self._sample_bash())
        self.assertIsNone(comparison["smaps_rollup_kb"]["Rss"]["execute_kb"])
        self.assertEqual(comparison["smaps_rollup_kb"]["Rss"]["bash_kb"], 3448)
        self.assertIsNone(comparison["smaps_rollup_kb"]["Rss"]["delta_kb"])
        self.assertEqual(comparison["top_contributors"], [])

        text = check_latency.format_rss_breakdown(comparison)
        self.assertIn("RSS breakdown (execute vs bash):", text)
        self.assertIn("Rss: execute n/a, bash 3448 KiB", text)

        empty_text = check_latency.format_rss_breakdown(
            check_latency.compare_rss_breakdowns(None, None)
        )
        self.assertIn("Rss: unavailable", empty_text)
        self.assertIn("minflt: unavailable", empty_text)

    def test_check_latency_cli_opt_in_and_default_backwards_compat(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "execute"
            binary.write_bytes(b"synthetic")
            budget = root / "budget.json"
            budget.write_text("{}", encoding="utf-8")
            default_out = root / "default.json"
            breakdown_out = root / "breakdown.json"
            report = check_latency.collect_rss_breakdown_report(
                [str(binary), "--version"],
                process_measurer=lambda _cmd, proc_root="/proc": self._sample_execute(),
                bash_measurer=lambda bash_binary=None, proc_root="/proc": self._sample_bash(),
            )

            default_stdout = io.StringIO()
            with mock.patch.object(
                check_latency, "time_program", return_value=([1.5], 5568.0)
            ), mock.patch.object(
                check_latency,
                "stage_installed_binary",
                side_effect=lambda _b: contextlib.nullcontext(binary),
            ), contextlib.redirect_stdout(default_stdout):
                status = check_latency.main(
                    [
                        str(binary),
                        str(budget),
                        "--runs",
                        "1",
                        "--warmup",
                        "0",
                        "--json-out",
                        str(default_out),
                    ]
                )
            self.assertEqual(status, 0)
            self.assertNotIn("RSS breakdown", default_stdout.getvalue())
            self.assertNotIn("rss_breakdown", json.loads(default_out.read_text(encoding="utf-8")))

            breakdown_stdout = io.StringIO()
            with mock.patch.object(
                check_latency, "time_program", return_value=([1.5], 5568.0)
            ), mock.patch.object(
                check_latency,
                "stage_installed_binary",
                side_effect=lambda _b: contextlib.nullcontext(binary),
            ), mock.patch.object(
                check_latency, "collect_rss_breakdown_report", return_value=report
            ), contextlib.redirect_stdout(breakdown_stdout):
                status = check_latency.main(
                    [
                        str(binary),
                        str(budget),
                        "--runs",
                        "1",
                        "--warmup",
                        "0",
                        "--rss-breakdown",
                        "--json-out",
                        str(breakdown_out),
                    ]
                )
            self.assertEqual(status, 0)
            self.assertIn("RSS breakdown (execute vs bash):", breakdown_stdout.getvalue())
            self.assertIn("delta +2120 KiB", breakdown_stdout.getvalue())
            payload = json.loads(breakdown_out.read_text(encoding="utf-8"))
            self.assertEqual(payload["rss_breakdown"]["comparison"]["smaps_rollup_kb"]["Rss"]["delta_kb"], 2120)

    def test_compare_latency_cli_opt_in_and_default_backwards_compat(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifests = root / "manifests"
            manifests.mkdir()
            (manifests / "printf.json").write_text("{}", encoding="utf-8")
            default_out = root / "default.json"
            breakdown_out = root / "breakdown.json"
            sample_report = check_latency.collect_rss_breakdown_report(
                [sys.executable, "--version"],
                process_measurer=lambda _cmd, proc_root="/proc": self._sample_execute(),
                bash_measurer=lambda bash_binary=None, proc_root="/proc": self._sample_bash(),
            )

            default_stdout = io.StringIO()
            with contextlib.redirect_stdout(default_stdout):
                status = compare_latency.main(
                    [
                        "--baseline",
                        sys.executable,
                        "--candidate",
                        sys.executable,
                        "--manifest-dir",
                        str(manifests),
                        "--only",
                        "version",
                        "--runs",
                        "1",
                        "--warmup",
                        "0",
                        "--json-out",
                        str(default_out),
                    ],
                    runner=lambda _cmd: (1.0, 5000.0, 0, ""),
                )
            self.assertEqual(status, 0)
            self.assertNotIn("RSS breakdown", default_stdout.getvalue())
            self.assertNotIn("rss_breakdown", json.loads(default_out.read_text(encoding="utf-8")))

            breakdown_stdout = io.StringIO()
            with contextlib.redirect_stdout(breakdown_stdout):
                status = compare_latency.main(
                    [
                        "--baseline",
                        sys.executable,
                        "--candidate",
                        sys.executable,
                        "--baseline-label",
                        "old",
                        "--candidate-label",
                        "new",
                        "--manifest-dir",
                        str(manifests),
                        "--only",
                        "version",
                        "--runs",
                        "1",
                        "--warmup",
                        "0",
                        "--rss-breakdown",
                        "--json-out",
                        str(breakdown_out),
                    ],
                    runner=lambda _cmd: (1.0, 5000.0, 0, ""),
                    rss_breakdown_collector=lambda _cmd: sample_report,
                )
            self.assertEqual(status, 0)
            output = breakdown_stdout.getvalue()
            self.assertIn("RSS breakdown (old vs bash):", output)
            self.assertIn("RSS breakdown (new vs bash):", output)
            payload = json.loads(breakdown_out.read_text(encoding="utf-8"))
            self.assertIn("rss_breakdown", payload)
            self.assertEqual(set(payload["rss_breakdown"]), {"baseline", "candidate"})
            self.assertEqual(
                payload["rss_breakdown"]["candidate"]["comparison"]["page_faults"]["minflt"]["delta"],
                225,
            )


if __name__ == "__main__":
    unittest.main()
