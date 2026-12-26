#!/usr/bin/env python3
"""Contract checks for the nightly soak suite and wider platform matrix (issue #91).

Verifies:
- YAML validity of .github/workflows/platforms.yml and .github/workflows/soak.yml via ruby -ryaml.
- Every uses: reference in platforms.yml and soak.yml is pinned to a 40-char commit SHA.
- linux-arm64 and alpine-static run full lib + integration test suites (with test-fixtures and bins),
  not just library or smoke checks.
- Every Arch container job in platforms.yml is blocking (no continue-on-error: true) and digest-pinned.
- tools/soak.py enforces strict RSS, FD, thread, zombie, and exit-code assertions and emits valid
  structured JSON summaries across service, live, and graph scenarios.
"""

from __future__ import annotations

import json
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
PLATFORMS_WORKFLOW = ROOT / ".github" / "workflows" / "platforms.yml"
SOAK_WORKFLOW = ROOT / ".github" / "workflows" / "soak.yml"
USES_RE = re.compile(r"^\s*(?:-\s+)?uses:\s*(\S+)", re.MULTILINE)
PINNED_SHA_RE = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")
DIGEST_IMAGE_RE = re.compile(r"archlinux:[^\s\"']+@sha256:[0-9a-f]{64}")

sys.path.insert(0, str(ROOT / "tools"))
import soak  # noqa: E402


def load_workflow_with_ruby(path: pathlib.Path) -> dict:
    script = (
        "require 'yaml'; require 'json'; "
        "data = YAML.load_file(ARGV[0]); "
        "raise 'workflow root must be a mapping' unless data.is_a?(Hash); "
        "puts JSON.generate(data)"
    )
    proc = subprocess.run(
        ["ruby", "-ryaml", "-e", script, str(path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise AssertionError(f"ruby -ryaml failed for {path}: {proc.stderr or proc.stdout}")
    return json.loads(proc.stdout)


def job_shell_text(job: dict) -> str:
    return "\n".join(str(step.get("run", "")) for step in job.get("steps", []))


class WorkflowMatrixTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.platforms = load_workflow_with_ruby(PLATFORMS_WORKFLOW)
        cls.soak = load_workflow_with_ruby(SOAK_WORKFLOW)
        cls.platforms_text = PLATFORMS_WORKFLOW.read_text(encoding="utf-8")
        cls.soak_text = SOAK_WORKFLOW.read_text(encoding="utf-8")

    def test_workflows_parse_as_valid_yaml_via_ruby(self) -> None:
        self.assertIn("jobs", self.platforms)
        self.assertIn("jobs", self.soak)
        self.assertIsInstance(self.platforms["jobs"], dict)
        self.assertIsInstance(self.soak["jobs"], dict)

    def test_every_uses_action_is_pinned_to_40_char_sha(self) -> None:
        for name, text in (
            ("platforms.yml", self.platforms_text),
            ("soak.yml", self.soak_text),
        ):
            refs = USES_RE.findall(text)
            self.assertTrue(refs, f"expected at least one uses: step in {name}")
            for ref in refs:
                with self.subTest(workflow=name, ref=ref):
                    self.assertRegex(ref, PINNED_SHA_RE)

    def test_msrv_job_checks_documented_minimum(self) -> None:
        msrv = self.platforms["jobs"]["msrv"]
        self.assertEqual(msrv.get("continue-on-error"), None)
        toolchain_steps = [
            s for s in msrv.get("steps", []) if "dtolnay/rust-toolchain" in str(s.get("uses", ""))
        ]
        self.assertEqual(len(toolchain_steps), 1)
        self.assertEqual(str(toolchain_steps[0].get("with", {}).get("toolchain")), "1.89.0")

    def test_linux_arm64_runs_full_integration_suite(self) -> None:
        job = self.platforms["jobs"]["linux-arm64"]
        self.assertNotEqual(job.get("continue-on-error"), True)
        self.assertEqual(job.get("runs-on"), "ubuntu-24.04-arm")
        run_text = job_shell_text(job)
        self.assertIn("cargo build --locked --features full,test-fixtures --bins", run_text)
        self.assertIn(
            "cargo test --locked --features full,test-fixtures --lib --tests", run_text
        )
        self.assertIn("--test-threads=1", run_text)
        self.assertIn("target/release/execute --version", run_text)

    def test_alpine_static_builds_static_musl_and_runs_full_integration_suite(self) -> None:
        job = self.platforms["jobs"]["alpine-static"]
        self.assertNotEqual(job.get("continue-on-error"), True)
        run_text = job_shell_text(job)
        self.assertIn("+crt-static", run_text)
        self.assertIn('grep -q "static"', run_text)
        self.assertIn("smoke.program", run_text)
        self.assertIn(
            "cargo build --locked --features full,test-fixtures --target x86_64-unknown-linux-musl --bins",
            run_text,
        )
        self.assertIn(
            "cargo test --locked --features full,test-fixtures --target x86_64-unknown-linux-musl --lib --tests",
            run_text,
        )
        self.assertIn("--test-threads=1", run_text)

    def test_arch_container_job_is_blocking_digest_pinned_and_runs_full_suite(self) -> None:
        arch_jobs = {
            job_id: job
            for job_id, job in self.platforms["jobs"].items()
            if "arch" in job_id.lower() or "archlinux" in json.dumps(job).lower()
        }
        self.assertTrue(arch_jobs, "expected at least one Arch container job in platforms.yml")
        for job_id, job in arch_jobs.items():
            with self.subTest(job=job_id):
                self.assertNotEqual(
                    job.get("continue-on-error"),
                    True,
                    f"{job_id} must be blocking (no continue-on-error: true)",
                )
                for step in job.get("steps", []):
                    self.assertNotEqual(step.get("continue-on-error"), True)
                run_text = job_shell_text(job)
                self.assertRegex(run_text, DIGEST_IMAGE_RE)
                self.assertIn("cargo build --locked --features full,test-fixtures --bins", run_text)
                self.assertIn(
                    "cargo test --locked --features full,test-fixtures --lib --tests", run_text
                )
                self.assertIn("--test-threads=1", run_text)

    def test_soak_workflow_covers_all_scenarios_with_explicit_thresholds_and_artifacts(self) -> None:
        soak_job = self.soak["jobs"]["soak"]
        scenarios = soak_job["strategy"]["matrix"]["scenario"]
        self.assertEqual(set(scenarios), {"service", "live", "graph"})
        run_text = job_shell_text(soak_job)
        self.assertIn("python3 tools/soak.py", run_text)
        for flag in (
            "--duration 3600",
            "--warmup 300",
            "--interval 5",
            "--rss-growth-pct",
            "--fd-slack",
            "--thread-slack",
            "--out",
        ):
            self.assertIn(flag, run_text)
        upload_steps = [
            s
            for s in soak_job.get("steps", [])
            if "actions/upload-artifact" in str(s.get("uses", ""))
        ]
        self.assertEqual(len(upload_steps), 1)
        self.assertEqual(upload_steps[0].get("if"), "always()")
        self.assertIn("report-failure", self.soak["jobs"])


class SoakAssertionAndSummaryTests(unittest.TestCase):
    LIMITS = {"rss_growth_pct": 10.0, "fd_slack": 2, "thread_slack": 1}

    def test_parse_status_valid_and_invalid(self) -> None:
        self.assertEqual(soak.parse_status("VmRSS:\t 4096 kB\nThreads:\t3\n"), (4096, 3))
        with self.assertRaises(ValueError):
            soak.parse_status("VmRSS:\t 4096 kB\n")
        with self.assertRaises(ValueError):
            soak.parse_status("Threads:\t3\n")

    def test_violations_fails_closed_without_post_baseline_samples(self) -> None:
        self.assertTrue(soak.violations([], 0, self.LIMITS))
        # Exactly one sample at warmup_index leaves zero post-baseline samples to compare.
        self.assertTrue(soak.violations([(1000, 2, 5)], 0, self.LIMITS))
        self.assertTrue(soak.violations([(900, 2, 5), (1000, 2, 5)], 1, self.LIMITS))

    def test_violations_detects_rss_fd_and_thread_growth(self) -> None:
        baseline = (1000, 2, 5)
        self.assertEqual(soak.violations([baseline, (1050, 3, 7)], 0, self.LIMITS), [])
        failures = soak.violations([baseline, (1250, 5, 9)], 0, self.LIMITS)
        self.assertTrue(any("RSS grew" in f for f in failures), failures)
        self.assertTrue(any("descriptors rose" in f for f in failures), failures)
        self.assertTrue(any("threads rose" in f for f in failures), failures)

    def test_finish_and_validate_summary_for_clean_and_early_exit(self) -> None:
        samples = [(1000, 2, 5), (1000, 2, 5), (1020, 2, 6)]
        report = soak.finish("service", samples, None, 0, 5.0, 5.0, self.LIMITS)
        self.assertTrue(report["ok"])
        self.assertFalse(report["exited_early"])
        self.assertTrue(report["clean_exit"])
        self.assertEqual(report["exit_status"], 0)
        self.assertEqual(report["summary"]["rss_kb"]["baseline"], 1000)
        self.assertEqual(report["summary"]["rss_kb"]["growth_pct"], 2.0)
        self.assertEqual(report["summary"]["fds"]["delta"], 1)
        self.assertEqual(report["summary"]["threads"]["delta"], 0)
        self.assertEqual(soak.validate_summary(report), [])

        early = soak.finish("service", samples, 139, 139, 5.0, 5.0, self.LIMITS)
        self.assertFalse(early["ok"])
        self.assertTrue(early["exited_early"])
        self.assertFalse(early["clean_exit"])
        self.assertEqual(early["exit_status"], 139)
        self.assertEqual(soak.validate_summary(early), [])

    def test_validate_summary_accepts_graph_and_rejects_broken_contracts(self) -> None:
        graph_report = {
            "scenario": "graph",
            "ok": True,
            "exited_early": False,
            "exit_status": 0,
            "clean_exit": True,
            "limits": dict(self.LIMITS),
            "failures": [],
            "runs": 9,
            "summary": {
                "runs": 9,
                "failed_runs": 0,
                "rss_kb": {
                    "first_third_peak": 2000,
                    "middle_third_peak": 2100,
                    "last_third_peak": 2150,
                    "growth_pct": 7.5,
                },
                "threads": {
                    "first_third_peak": 2,
                    "middle_third_peak": 2,
                    "last_third_peak": 2,
                    "delta": 0,
                },
                "fds": {
                    "first_third_peak": 8,
                    "middle_third_peak": 8,
                    "last_third_peak": 9,
                    "delta": 1,
                },
            },
        }
        self.assertEqual(soak.validate_summary(graph_report), [])

        bad_exit = dict(graph_report, clean_exit=False)
        self.assertTrue(soak.validate_summary(bad_exit))

        bad_ok = dict(graph_report, failures=["RSS grew"])
        self.assertTrue(soak.validate_summary(bad_ok))

        missing_metric = json.loads(json.dumps(graph_report))
        del missing_metric["summary"]["fds"]["delta"]
        self.assertTrue(soak.validate_summary(missing_metric))

        null_summary_ok = dict(graph_report, summary=None)
        self.assertTrue(soak.validate_summary(null_summary_ok))

    def test_zombie_count_detects_only_z_state_children(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            proc = pathlib.Path(tmp)
            tid_dir = proc / "100" / "task" / "100"
            tid_dir.mkdir(parents=True)
            (tid_dir / "children").write_text("101 102\n", encoding="utf-8")

            child_z = proc / "101"
            child_z.mkdir()
            (child_z / "status").write_text("Name:\tsh\nState:\tZ (zombie)\n", encoding="utf-8")

            child_s = proc / "102"
            child_s.mkdir()
            (child_s / "status").write_text("Name:\tsh\nState:\tS (sleeping)\n", encoding="utf-8")

            self.assertEqual(soak.zombie_count(100, proc_root=proc), 1)
            (child_z / "status").write_text("Name:\tsh\nState:\tR (running)\n", encoding="utf-8")
            self.assertEqual(soak.zombie_count(100, proc_root=proc), 0)

    def test_run_peak_violations_strictness(self) -> None:
        rising = [(2000, 2, 8)] * 3 + [(7000, 2, 8)] * 3 + [(9000, 2, 8)] * 3
        self.assertTrue(any("kept rising" in f for f in soak.run_peak_violations(rising, self.LIMITS)))
        single_spike = [(2000, 2, 8)] * 6 + [(9000, 2, 8), (2000, 2, 8), (2000, 2, 8)]
        self.assertEqual(soak.run_peak_violations(single_spike, self.LIMITS), [])
        fd_drift = [(2000, 2, 8)] * 6 + [(2000, 2, 15)] * 3
        self.assertTrue(any("descriptors" in f for f in soak.run_peak_violations(fd_drift, self.LIMITS)))
        self.assertTrue(soak.run_peak_violations([(2000, 2, 8)] * 5, self.LIMITS))


if __name__ == "__main__":
    unittest.main()
