#!/usr/bin/env python3
"""Regression checks for the nightly flaky-test detection job (#89).

The job itself lives in .github/workflows/flaky.yml: the suite runs twenty
times on every OS with cargo-nextest and no retries, and tools/collect_flaky.py
aggregates the JUnit reports, names every test that ever failed (with its
output), and exits nonzero so the job fails. These checks pin that contract:
the repeat wiring, the no-retry profile, and the reporter's exit behavior.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import collect_flaky


EXPECTED_OS = ("ubuntu-24.04", "macos-15", "windows-2022")
EXPECTED_RUNS = 20


def write_run(root: Path, run: str, cases: list[tuple[str, str, str, str, str]]) -> None:
    """Write one downloaded JUnit report. Each case is
    (classname, name, status, failure_detail, captured_output); status is
    "passed" or "failed".
    """
    folder = root / f"junit-{run}"
    folder.mkdir(parents=True, exist_ok=True)
    body = []
    for classname, name, status, detail, output in cases:
        if status == "failed":
            inner = f'<failure message="{detail}">{detail}</failure>'
            if output:
                inner += f"<system-err>{output}</system-err>"
        else:
            inner = ""
        body.append(f'<testcase classname="{classname}" name="{name}">{inner}</testcase>')
    (folder / "junit.xml").write_text(
        f"<testsuites><testsuite>{''.join(body)}</testsuite></testsuites>", encoding="utf-8"
    )


def run_collector(root: Path, *extra: str) -> tuple[int, str, Path, Path]:
    """Run the collector over one report directory; return
    (exit_code, stdout_summary, json_path, summary_path).
    """
    json_path = root / "flaky-report.json"
    summary_path = root / "summary.md"
    stdout = StringIO()
    with redirect_stdout(stdout):
        code = collect_flaky.main(
            [str(root), "--json", str(json_path), "--summary", str(summary_path), *extra]
        )
    return code, stdout.getvalue(), json_path, summary_path


class CollectorExitTests(unittest.TestCase):
    def test_all_passing_runs_report_zero(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_run(root, "ubuntu-24.04-1", [("s", "case", "passed", "", "")])
            write_run(root, "ubuntu-24.04-2", [("s", "case", "passed", "", "")])
            code, stdout, _, summary_path = run_collector(root)
            summary = summary_path.read_text(encoding="utf-8")
        self.assertEqual(code, 0)
        self.assertIn("No test failed in any run", stdout)
        self.assertIn("No test failed in any run", summary)

    def test_flaky_test_is_reported_with_output_and_fails(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_run(root, "ubuntu-24.04-1", [("s", "case", "failed", "boom", "child stderr")])
            write_run(root, "ubuntu-24.04-2", [("s", "case", "passed", "", "")])
            code, stdout, json_path, _ = run_collector(root)
            document = json.loads(json_path.read_text(encoding="utf-8"))
        self.assertEqual(code, 1)
        self.assertIn("**flaky**", stdout)
        self.assertIn("boom", stdout)
        self.assertIn("child stderr", stdout)
        self.assertEqual(document["tests"]["s case"]["status"], "flaky")

    def test_consistent_failure_is_failing(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for run in ("ubuntu-24.04-1", "ubuntu-24.04-2"):
                write_run(root, run, [("s", "case", "failed", "boom", "")])
            code, stdout, _, _ = run_collector(root)
        self.assertEqual(code, 1)
        self.assertIn("**failing**", stdout)

    def test_missing_run_report_fails_the_job(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_run(root, "ubuntu-24.04-1", [("s", "case", "passed", "", "")])
            code, stdout, _, _ = run_collector(
                root, "--expect-runs", "2", "--expect-os", "ubuntu-24.04"
            )
        self.assertEqual(code, 1)
        self.assertIn("junit-ubuntu-24.04-2", stdout)

    def test_unreadable_report_fails_the_job(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            folder = root / "junit-ubuntu-24.04-1"
            folder.mkdir(parents=True, exist_ok=True)
            (folder / "junit.xml").write_text("not xml at all", encoding="utf-8")
            code, stdout, _, _ = run_collector(root)
        self.assertEqual(code, 1)
        self.assertIn("Unreadable reports", stdout)

    def test_mismatched_expect_flags_are_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaises(SystemExit) as raised:
                collect_flaky.main([directory, "--expect-runs", "2"])
        self.assertEqual(raised.exception.code, 2)

    def test_markdown_out_and_flake_rate_metrics(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            # s ok: passed on both OSes (2/2 passed)
            # s flaky: 1 fail / 1 pass on ubuntu (50.0% flaky), 2/2 pass on windows (0.0% passed)
            # s broken: 2/2 fail on windows (100.0% failing), 1/1 pass on ubuntu (0.0% passed)
            write_run(
                root,
                "ubuntu-24.04-1",
                [
                    ("s", "ok", "passed", "", ""),
                    ("s", "flaky", "failed", "intermittent", "stderr-1"),
                    ("s", "broken", "passed", "", ""),
                ],
            )
            write_run(
                root,
                "ubuntu-24.04-2",
                [
                    ("s", "ok", "passed", "", ""),
                    ("s", "flaky", "passed", "", ""),
                ],
            )
            write_run(
                root,
                "windows-2022-1",
                [
                    ("s", "ok", "passed", "", ""),
                    ("s", "flaky", "passed", "", ""),
                    ("s", "broken", "failed", "consistent", ""),
                ],
            )
            write_run(
                root,
                "windows-2022-2",
                [
                    ("s", "ok", "passed", "", ""),
                    ("s", "flaky", "passed", "", ""),
                    ("s", "broken", "failed", "consistent", ""),
                ],
            )
            markdown_path = root / "nested" / "flaky-summary.md"
            markdown_path.parent.mkdir(parents=True, exist_ok=True)
            markdown_path.write_text("stale content", encoding="utf-8")
            code, stdout, json_path, _ = run_collector(
                root, "--markdown-out", str(markdown_path)
            )
            markdown = markdown_path.read_text(encoding="utf-8")
            document = json.loads(json_path.read_text(encoding="utf-8"))

        self.assertEqual(code, 1)
        self.assertEqual(markdown, stdout)
        self.assertNotIn("stale content", markdown)
        self.assertIn("(1 passed, 1 flaky, 1 failing)", markdown)
        self.assertIn("## Per-OS summary", markdown)
        self.assertIn("flake rate 25.0%", markdown)
        self.assertIn("flake rate 66.7%", markdown)

        summary = document["summary"]
        self.assertEqual(summary["total_tests"], 3)
        self.assertEqual(summary["passed_tests"], 1)
        self.assertEqual(summary["flaky_tests"], 1)
        self.assertEqual(summary["failing_tests"], 1)

        ubuntu = summary["by_os"]["junit-ubuntu-24.04"]
        self.assertEqual(ubuntu["status"], "flaky")
        self.assertEqual(ubuntu["passed"], 4)
        self.assertEqual(ubuntu["failed"], 1)
        self.assertAlmostEqual(ubuntu["flake_rate"], 0.2, places=4)
        self.assertEqual(ubuntu["passed_tests"], 2)
        self.assertEqual(ubuntu["flaky_tests"], 1)
        self.assertEqual(ubuntu["failing_tests"], 0)

        windows = summary["by_os"]["junit-windows-2022"]
        self.assertEqual(windows["status"], "failing")
        self.assertEqual(windows["passed"], 4)
        self.assertEqual(windows["failed"], 2)
        self.assertAlmostEqual(windows["flake_rate"], 0.3333, places=4)
        self.assertEqual(windows["passed_tests"], 2)
        self.assertEqual(windows["flaky_tests"], 0)
        self.assertEqual(windows["failing_tests"], 1)

        flaky_entry = document["tests"]["s flaky"]
        self.assertEqual(flaky_entry["status"], "flaky")
        self.assertAlmostEqual(flaky_entry["flake_rate"], 0.25, places=4)
        self.assertEqual(flaky_entry["by_os"]["junit-ubuntu-24.04"]["status"], "flaky")
        self.assertAlmostEqual(
            flaky_entry["by_os"]["junit-ubuntu-24.04"]["flake_rate"], 0.5, places=4
        )
        self.assertEqual(flaky_entry["by_os"]["junit-windows-2022"]["status"], "passed")
        self.assertEqual(flaky_entry["by_os"]["junit-windows-2022"]["flake_rate"], 0.0)

        broken_entry = document["tests"]["s broken"]
        self.assertEqual(broken_entry["status"], "failing")
        self.assertAlmostEqual(broken_entry["flake_rate"], 0.6667, places=4)
        self.assertEqual(broken_entry["by_os"]["junit-windows-2022"]["status"], "failing")
        self.assertEqual(broken_entry["by_os"]["junit-windows-2022"]["flake_rate"], 1.0)
        self.assertEqual(broken_entry["by_os"]["junit-ubuntu-24.04"]["status"], "passed")

    def test_sleep_audit_standalone_and_combined(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tests_dir = root / "tests"
            tests_dir.mkdir()
            (tests_dir / "alpha.rs").write_text(
                "\n".join(
                    [
                        "// thread::sleep(Duration::from_millis(1));",
                        "/* thread::sleep(Duration::from_millis(2));",
                        "   still comment thread::sleep(Duration::from_secs(3)); */",
                        'let note = "http://example"; std::thread::sleep(Duration::from_millis(25));',
                        "thread::sleep(Duration::from_secs(1));",
                    ]
                ),
                encoding="utf-8",
            )
            (tests_dir / "clean.rs").write_text("fn ok() {}\n", encoding="utf-8")
            (tests_dir / "nested").mkdir()
            (tests_dir / "nested" / "beta.rs").write_text(
                "thread::sleep(delay);\n", encoding="utf-8"
            )

            standalone_json = root / "sleep.json"
            standalone_md = root / "sleep.md"
            stdout = StringIO()
            with redirect_stdout(stdout):
                code = collect_flaky.main(
                    [
                        "--sleep-audit",
                        str(tests_dir),
                        "--json",
                        str(standalone_json),
                        "--markdown-out",
                        str(standalone_md),
                    ]
                )
            self.assertEqual(code, 0)
            audit = json.loads(standalone_json.read_text(encoding="utf-8"))
            self.assertEqual(audit["total_calls"], 3)
            self.assertEqual(audit["files_with_sleeps"], 2)
            self.assertEqual(
                [(e["file"], e["line"], e["duration"]) for e in audit["entries"]],
                [
                    ("alpha.rs", 4, "25 millis"),
                    ("alpha.rs", 5, "1 secs"),
                    ("nested/beta.rs", 1, None),
                ],
            )
            md = standalone_md.read_text(encoding="utf-8")
            self.assertEqual(md, stdout.getvalue())
            self.assertIn("# Sleep audit", md)
            self.assertIn("`alpha.rs:4`", md)
            self.assertIn("`nested/beta.rs:1`", md)
            self.assertIn("`dynamic`", md)

            reports = root / "reports"
            write_run(reports, "ubuntu-24.04-1", [("s", "case", "passed", "", "")])
            combined_code, combined_out, combined_json_path, _ = run_collector(
                reports, "--sleep-audit", str(tests_dir)
            )
            combined_json = json.loads(combined_json_path.read_text(encoding="utf-8"))
            self.assertEqual(combined_code, 0)
            self.assertIn("## Sleep audit", combined_out)
            self.assertEqual(combined_json["sleep_audit"]["total_calls"], 3)

    def test_sleep_audit_missing_directory_fails(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            missing = Path(directory) / "does-not-exist"
            code = collect_flaky.main(["--sleep-audit", str(missing)])
        self.assertEqual(code, 2)


class NightlyJobContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflow_path = ROOT / ".github/workflows/flaky.yml"
        cls.workflow = cls.workflow_path.read_text(encoding="utf-8")
        cls.profile = (ROOT / ".config/nextest.toml").read_text(encoding="utf-8")
        result = subprocess.run(
            [
                "ruby",
                "-ryaml",
                "-rjson",
                "-e",
                "puts JSON.generate(YAML.safe_load_file(ARGV[0], aliases: true))",
                str(cls.workflow_path),
            ],
            check=True,
            capture_output=True,
            text=True,
        )
        cls.parsed_workflow = json.loads(result.stdout)

    def test_repeat_job_is_scheduled_nightly_and_dispatchable(self) -> None:
        self.assertIn("schedule:", self.workflow)
        self.assertIn("cron:", self.workflow)
        self.assertIn("workflow_dispatch:", self.workflow)

    def test_repeat_job_covers_every_os(self) -> None:
        self.assertEqual(self.workflow.count("os: [ubuntu-24.04, macos-15, windows-2022]"), 2)
        for platform in EXPECTED_OS:
            self.assertIn(f"--expect-os {platform}", self.workflow)

    def test_repeat_job_runs_twenty_times_with_no_retries(self) -> None:
        match = re.search(r"(?m)^\s*run: \[(.*?)\]\s*$", self.workflow)
        self.assertIsNotNone(match, "flaky.yml must pin the repeat count in its matrix")
        runs = [entry.strip() for entry in match.group(1).split(",")]
        self.assertEqual(len(runs), EXPECTED_RUNS)
        self.assertIn("--profile flaky", self.workflow)
        self.assertIn(f"--expect-runs {EXPECTED_RUNS}", self.workflow)

    def test_repeat_job_reports_failures_with_output_and_fails(self) -> None:
        self.assertIn("python3 tools/collect_flaky.py junit", self.workflow)
        self.assertIn("$GITHUB_STEP_SUMMARY", self.workflow)
        self.assertIn("--markdown-out flaky-summary.md", self.workflow)
        self.assertIn("--sleep-audit tests", self.workflow)
        self.assertIn("flaky-report.json", self.workflow)

    def test_workflow_yaml_parses_and_pins_all_actions_by_sha(self) -> None:
        sha_pin = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")
        jobs = self.parsed_workflow["jobs"]
        uses_count = 0
        for job_name, job in jobs.items():
            for step in job.get("steps", []):
                if "uses" in step:
                    uses_count += 1
                    self.assertRegex(
                        step["uses"],
                        sha_pin,
                        f"job {job_name!r} action {step['uses']!r} must be pinned to a 40-char SHA",
                    )
        self.assertGreater(uses_count, 0)

    def test_scheduled_failure_auto_issue_job_contract(self) -> None:
        report_job = self.parsed_workflow["jobs"]["report-failure"]
        self.assertEqual(report_job["if"], "failure() && github.event_name == 'schedule'")
        self.assertEqual(report_job["permissions"]["issues"], "write")
        self.assertEqual(report_job["permissions"]["contents"], "read")
        self.assertEqual(report_job["needs"], ["build", "run", "collect"])
        env = report_job["env"]
        for key in ("GH_TOKEN", "ISSUE_TITLE", "RUN_URL", "COMMIT_SHA", "BUILD_RESULT", "RUN_RESULT", "COLLECT_RESULT"):
            self.assertIn(key, env)
        script = report_job["steps"][0]["run"]
        self.assertIn("gh issue list", script)
        self.assertIn("gh issue comment", script)
        self.assertIn("gh issue create", script)
        self.assertNotIn("${{", script)

    def test_slow_pipe_diagnostic_test_has_no_thread_sleep(self) -> None:
        audit = collect_flaky.audit_sleeps(ROOT / "tests")
        slow_pipe = [
            entry
            for entry in audit["entries"]
            if entry["file"] == "issue_89_slow_pipe_diagnostic.rs"
        ]
        self.assertEqual(slow_pipe, [])

    def test_flaky_nextest_profile_disables_retries_and_keeps_failure_output(self) -> None:
        profile = self.profile.split("[profile.flaky]", maxsplit=1)[1]
        profile = profile.split("[", maxsplit=1)[0]
        self.assertIn("retries = 0", profile)
        junit = self.profile.split("[profile.flaky.junit]", maxsplit=1)[1]
        self.assertIn("store-failure-output = true", junit)


if __name__ == "__main__":
    unittest.main()
