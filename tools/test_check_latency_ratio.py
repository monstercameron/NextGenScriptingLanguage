#!/usr/bin/env python3
"""Check ratio gating, RSS isolation, manifest modes, and budget regeneration."""
import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

# The tool sits beside this file; make the import work under unittest discovery as well.
TOOLS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOLS_DIR))

from check_latency import budget_limit, main, run_once, run_ratio_gate  # noqa: E402
import check_latency  # noqa: E402
import regenerate_latency_budget as regenerate  # noqa: E402


def report(revision, rows):
    """Build a bash_compare-shaped report from {key: (bash_ms, execute_ms)}."""
    return {
        "metadata": {
            "source_revision": revision,
            "platform": "Linux-6.8",
            "machine": "x86_64",
            "manifest_dir": "manifests",
        },
        "results": [
            {"key": key, "bash": {"median_ms": bash}, "execute": {"median_ms": execute}}
            for key, (bash, execute) in rows.items()
        ],
    }


class RatioGateTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="execute-ratio-gate-")
        self.root = Path(self.directory.name)

    def tearDown(self):
        self.directory.cleanup()

    def write(self, name, payload):
        path = self.root / name
        path.write_text(json.dumps(payload), encoding="utf-8")
        return path

    def test_twenty_percent_worse_ratio_fails(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        candidate = self.write("candidate.json", report("bbb222", {"startup": (10.0, 24.0)}))
        self.assertEqual(run_ratio_gate(baseline, candidate), 1)

    def test_unchanged_ratio_passes_even_when_absolute_times_move(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        candidate = self.write("candidate.json", report("bbb222", {"startup": (12.0, 24.0)}))
        self.assertEqual(run_ratio_gate(baseline, candidate), 0)

    def test_regression_within_ten_percent_passes(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        candidate = self.write("candidate.json", report("bbb222", {"startup": (10.0, 21.8)}))
        self.assertEqual(run_ratio_gate(baseline, candidate), 0)

    def test_one_regressed_scenario_fails_the_gate(self):
        baseline = self.write(
            "baseline.json", report("aaa111", {"startup": (10.0, 20.0), "pipeline": (5.0, 10.0)})
        )
        candidate = self.write(
            "candidate.json", report("bbb222", {"startup": (10.0, 20.0), "pipeline": (5.0, 12.5)})
        )
        self.assertEqual(run_ratio_gate(baseline, candidate), 1)

    def test_missing_report_is_an_error_not_a_pass(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        self.assertEqual(run_ratio_gate(baseline, self.root / "absent.json"), 2)

    def test_identical_revisions_are_refused(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        candidate = self.write("candidate.json", report("aaa111", {"startup": (10.0, 24.0)}))
        self.assertEqual(run_ratio_gate(baseline, candidate), 2)

    def test_main_requires_both_ratio_reports(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        self.assertEqual(
            main([str(self.root / "execute"), str(self.root / "budget.json"), "--ratio-baseline", str(baseline)]),
            2,
        )

    def test_main_ratio_mode_exits_without_timing(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        candidate = self.write("candidate.json", report("bbb222", {"startup": (10.0, 24.0)}))
        status = main(
            [
                str(self.root / "execute"),
                str(self.root / "budget.json"),
                "--ratio-baseline",
                str(baseline),
                "--ratio-candidate",
                str(candidate),
            ]
        )
        self.assertEqual(status, 1)

    def test_ratio_gate_rejects_invalid_json_and_out_of_range_threshold(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        bad = self.root / "bad.json"
        bad.write_text("{not-json", encoding="utf-8")
        self.assertEqual(run_ratio_gate(baseline, bad), 2)
        candidate = self.write("candidate.json", report("bbb222", {"startup": (10.0, 20.0)}))
        self.assertEqual(run_ratio_gate(baseline, candidate, max_regression=1.0), 2)

    def test_ratio_gate_works_without_tools_dir_on_sys_path(self):
        baseline = self.write("baseline.json", report("aaa111", {"startup": (10.0, 20.0)}))
        candidate = self.write("candidate.json", report("bbb222", {"startup": (10.0, 24.0)}))
        tools_str = str(TOOLS_DIR)
        original_path = list(sys.path)
        cached = sys.modules.pop("check_bash_ratio_regression", None)
        try:
            sys.path[:] = [entry for entry in sys.path if entry != tools_str]
            self.assertEqual(run_ratio_gate(baseline, candidate), 1)
        finally:
            sys.path[:] = original_path
            if cached is not None:
                sys.modules["check_bash_ratio_regression"] = cached


class RssIsolationTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="execute-rss-isolation-")
        self.root = Path(self.directory.name)

    def tearDown(self):
        self.directory.cleanup()

    def test_run_once_reports_gnu_time_child_rss_not_parent_peak(self):
        marker = self.root / "time-called"
        wrapper = self.root / "fake-gnu-time"
        wrapper.write_text(
            "#!/usr/bin/env python3\n"
            "import pathlib, sys\n"
            f"pathlib.Path({str(marker)!r}).write_text(' '.join(sys.argv[1:]), encoding='utf-8')\n"
            "# Report a child peak far below Python's own RSS to prove parent peak is ignored.\n"
            "out = pathlib.Path(sys.argv[sys.argv.index('-o') + 1])\n"
            "out.write_text('4096\\n', encoding='utf-8')\n",
            encoding="utf-8",
        )
        wrapper.chmod(0o755)
        with mock.patch.object(check_latency, "gnu_time", return_value=str(wrapper)):
            elapsed, rss, returncode, message = run_once([sys.executable, "-c", "pass"])
        self.assertEqual(returncode, 0, message)
        self.assertGreaterEqual(elapsed, 0.0)
        self.assertEqual(rss, 4096.0)
        self.assertIn("-f %M -o", marker.read_text(encoding="utf-8"))

    def test_run_once_skips_rss_invocation_when_child_fails(self):
        marker = self.root / "time-called"
        wrapper = self.root / "fake-gnu-time"
        wrapper.write_text(
            "#!/usr/bin/env python3\n"
            "import pathlib\n"
            f"pathlib.Path({str(marker)!r}).write_text('called', encoding='utf-8')\n",
            encoding="utf-8",
        )
        wrapper.chmod(0o755)
        with mock.patch.object(check_latency, "gnu_time", return_value=str(wrapper)):
            _, rss, returncode, _ = run_once([sys.executable, "-c", "import sys; sys.exit(7)"])
        self.assertEqual(returncode, 7)
        self.assertIsNone(rss)
        self.assertFalse(marker.exists())

    def test_run_once_returns_none_without_gnu_time(self):
        with mock.patch.object(check_latency, "gnu_time", return_value=None):
            _, rss, returncode, _ = run_once([sys.executable, "-c", "pass"])
        self.assertEqual(returncode, 0)
        self.assertIsNone(rss)

    def _run_with_mocked_rss(self, version_rss, hot_loop_rss):
        binary = self.root / "execute"
        binary.write_bytes(b"synthetic")
        budget = self.root / "budget.json"
        budget.write_text("{}", encoding="utf-8")

        def fake_time(_binary, _arguments, _runs, _warmup, label):
            if label == "version":
                return [1.0], version_rss
            if label == "hot_loop":
                return [10.0], hot_loop_rss
            return [2.0], (version_rss if version_rss is not None else None)

        output = io.StringIO()
        with mock.patch.object(check_latency, "time_program", side_effect=fake_time), \
             mock.patch.object(
                 check_latency,
                 "stage_installed_binary",
                 side_effect=lambda _b: contextlib.nullcontext(binary),
             ), \
             contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            return main([str(binary), str(budget), "--require-rss", "--runs", "1", "--warmup", "0"])

    def test_require_rss_rejects_identical_and_missing_peaks_and_accepts_distinct(self):
        self.assertEqual(self._run_with_mocked_rss(14824.0, 14824.0), 1)
        self.assertEqual(self._run_with_mocked_rss(None, 9216.0), 1)
        self.assertEqual(self._run_with_mocked_rss(5568.0, 9216.0), 0)


class ManifestTimingModeTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="execute-manifest-modes-")
        self.root = Path(self.directory.name)
        self.log = self.root / "invocations.jsonl"
        self.binary = self.root / "fake-execute"
        self.binary.write_text(
            "#!/usr/bin/env python3\n"
            "import json, pathlib, sys\n"
            f"log = pathlib.Path({str(self.log)!r})\n"
            "argv = sys.argv[1:]\n"
            "entry = {'exe': str(pathlib.Path(sys.argv[0]).resolve()), 'argv': argv}\n"
            "if argv == ['--version']:\n"
            "    with log.open('a', encoding='utf-8') as f: f.write(json.dumps(entry) + '\\n')\n"
            "    sys.exit(0)\n"
            "if '--manifest-dir' in argv:\n"
            "    mdir = pathlib.Path(argv[argv.index('--manifest-dir') + 1])\n"
            "else:\n"
            "    mdir = pathlib.Path(sys.argv[0]).resolve().parent.parent / 'manifests'\n"
            "entry['has_printf'] = (mdir / 'printf.json').is_file()\n"
            "with log.open('a', encoding='utf-8') as f: f.write(json.dumps(entry) + '\\n')\n"
            "sys.exit(0 if entry['has_printf'] else 1)\n",
            encoding="utf-8",
        )
        self.binary.chmod(0o755)
        self.budget = self.root / "budget.json"
        self.budget.write_text(
            json.dumps(
                {
                    "version_median_ms": 60000,
                    "one_line_median_ms": 60000,
                    "ten_step_median_ms": 60000,
                    "hot_loop_median_ms": 60000,
                }
            ),
            encoding="utf-8",
        )

    def tearDown(self):
        self.directory.cleanup()

    def test_default_mode_runs_staged_layout_without_manifest_flag(self):
        out = self.root / "samples.json"
        with contextlib.redirect_stdout(io.StringIO()):
            status = main(
                [str(self.binary), str(self.budget), "--runs", "1", "--warmup", "0", "--json-out", str(out)]
            )
        self.assertEqual(status, 0)
        payload = json.loads(out.read_text(encoding="utf-8"))
        self.assertTrue(payload["metadata"]["staged_installed_layout"])
        self.assertIsNone(payload["metadata"]["manifest_dir"])
        self.assertEqual(set(payload["results"]), {"version", "one_line", "ten_step", "hot_loop"})
        calls = [json.loads(line) for line in self.log.read_text(encoding="utf-8").splitlines()]
        raw_exe = str(self.binary.resolve())
        for call in calls:
            self.assertNotIn("--manifest-dir", call["argv"])
            self.assertNotEqual(call["exe"], raw_exe)
            if call["argv"] != ["--version"]:
                self.assertTrue(call["has_printf"])

    def test_manifest_dir_mode_separates_default_and_explicit_rows(self):
        explicit = self.root / "explicit-manifests"
        explicit.mkdir()
        (explicit / "printf.json").write_text("{}", encoding="utf-8")
        out = self.root / "samples.json"
        with contextlib.redirect_stdout(io.StringIO()):
            status = main(
                [
                    str(self.binary),
                    str(self.budget),
                    "--manifest-dir",
                    str(explicit),
                    "--runs",
                    "1",
                    "--warmup",
                    "0",
                    "--json-out",
                    str(out),
                ]
            )
        self.assertEqual(status, 0)
        payload = json.loads(out.read_text(encoding="utf-8"))
        self.assertEqual(payload["metadata"]["manifest_dir"], str(explicit))
        self.assertIn("one_line", payload["results"])
        self.assertIn("one_line_manifest_dir", payload["results"])
        self.assertIn("ten_step_manifest_dir", payload["results"])
        self.assertIn("hot_loop_manifest_dir", payload["results"])
        calls = [json.loads(line) for line in self.log.read_text(encoding="utf-8").splitlines()]
        raw_exe = str(self.binary.resolve())
        explicit_calls = [c for c in calls if "--manifest-dir" in c["argv"]]
        default_calls = [c for c in calls if "--manifest-dir" not in c["argv"]]
        self.assertTrue(explicit_calls)
        self.assertTrue(all(c["exe"] == raw_exe for c in explicit_calls))
        self.assertTrue(all(c["exe"] != raw_exe for c in default_calls))

    def test_manifest_dir_budget_inheritance_and_override(self):
        budget = {"one_line_median_ms": 5.0, "ten_step_median_ms": 8.0, "ten_step_manifest_dir_median_ms": 6.5}
        self.assertEqual(budget_limit(budget, "one_line_manifest_dir", "median_ms"), 5.0)
        self.assertEqual(budget_limit(budget, "ten_step_manifest_dir", "median_ms"), 6.5)

    def test_main_rejects_negative_warmup(self):
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(main([str(self.binary), str(self.budget), "--warmup", "-1"]), 1)


class BudgetRegenerationTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="execute-budget-regen-")
        self.root = Path(self.directory.name)

    def tearDown(self):
        self.directory.cleanup()

    def _sample(self, run_id, medians, rss=None, machine="x86_64", manifest_dir=None, staged=True):
        metadata = {
            "run_id": run_id,
            "platform": "Linux-6.11.0-x86_64",
            "machine": machine,
            "source_revision": "d" * 40,
            "binary_sha256": "ef" * 32,
            "python": "3.11.0",
            "manifest_dir": manifest_dir,
        }
        if staged:
            metadata["staged_installed_layout"] = True
        return {
            "metadata": metadata,
            "results": {
                key: {
                    "median_ms": val,
                    "p95_ms": val,
                    "runs": 20,
                    "max_rss_kb": (rss or {}).get(key),
                }
                for key, val in medians.items()
            },
        }

    def test_decimal_ceilings_avoid_float_drift_and_apply_floor(self):
        self.assertEqual(regenerate.ceiling_kb(100.0), 110)
        self.assertEqual(regenerate.ceiling_kb(5568.0), 6125)
        self.assertEqual(regenerate.ceiling_ms(1.0), 1.3)
        self.assertEqual(regenerate.ceiling_ms(10.01), 11.6)
        self.assertEqual(regenerate.ceiling_ms(4.3), 5.0)

    def test_regenerate_cli_roundtrip_and_guards(self):
        paths = []
        for run_id, med, peak in (("101", 10.0, 5000.0), ("102", 12.0, 5500.0), ("103", 11.0, 5200.0)):
            p = self.root / f"{run_id}.json"
            p.write_text(json.dumps(self._sample(run_id, {"one_line": med}, {"one_line": peak})), encoding="utf-8")
            paths.append(p)
        budget_path = self.root / "budget.json"
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(regenerate.main([*(str(p) for p in paths), "--output", str(budget_path)]), 0)
            self.assertEqual(regenerate.main([*(str(p) for p in paths), "--check", str(budget_path)]), 0)
        budget = json.loads(budget_path.read_text(encoding="utf-8"))
        self.assertEqual(budget["one_line_median_ms"], 12.7)
        self.assertEqual(budget["one_line_max_rss_kb"], 6050)
        self.assertIn("101", budget["note"])
        self.assertIn("x86_64", budget["note"])

        # Reject boolean medians/RSS so True/False never coerce to 1.0/0.0.
        bad_bool = self.root / "bool.json"
        payload = self._sample("201", {"one_line": 10.0}, {"one_line": 5000.0})
        payload["results"]["one_line"]["max_rss_kb"] = True
        bad_bool.write_text(json.dumps(payload), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "non-numeric max_rss_kb"):
            regenerate.load_sample(bad_bool)

        # Reject unstaged samples and fewer than 3 samples.
        unstaged = self.root / "unstaged.json"
        unstaged.write_text(json.dumps(self._sample("202", {"one_line": 10.0}, staged=False)), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "staged installed layout"):
            regenerate.load_sample(unstaged)
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(regenerate.main([str(paths[0]), str(paths[1]), "--output", str(budget_path)]), 2)

    def test_committed_linux_budgets_are_tightened_numeric_ceilings(self):
        latency = json.loads((TOOLS_DIR / "linux-latency-budget.json").read_text(encoding="utf-8"))
        bench = json.loads((TOOLS_DIR / "linux-bench-budget.json").read_text(encoding="utf-8"))
        for doc in (latency, bench):
            for key, value in doc.items():
                if key != "note":
                    self.assertIsInstance(value, (int, float), key)
                    self.assertGreater(value, 0, key)
        self.assertLessEqual(latency["version_median_ms"], 2.5)
        self.assertLessEqual(latency["hot_loop_median_ms"], 420.0)
        self.assertLessEqual(latency["version_max_rss_kb"], 10240)
        self.assertLessEqual(bench["ten_step_pipeline_median_ms"], 15.0)
        self.assertLessEqual(bench["applet_100_median_ms"], 5.0)
        self.assertLessEqual(bench["pipe_1mb_median_ms"], 15.0)
        self.assertEqual(bench["parallel_each_10000_max_threads"], 65)


if __name__ == "__main__":
    unittest.main()
