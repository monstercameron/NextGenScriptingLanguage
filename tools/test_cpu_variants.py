#!/usr/bin/env python3
"""Unit tests for issue #290 (CPU-specific Linux builds & fallback dispatch)."""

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
TOOL_PATH = ROOT / "tools" / "cpu_variants.py"

sys.path.insert(0, str(ROOT / "tools"))
import cpu_variants  # noqa: E402

PINNED_ACTION_RE = re.compile(
    r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)?@[0-9a-f]{40}$"
)
EXPECTED_ACTION_SHAS = {
    "actions/checkout": "3d3c42e5aac5ba805825da76410c181273ba90b1",
    "dtolnay/rust-toolchain": "686976e191b89faba57d3206551f0f330d8cb249",
    "Swatinem/rust-cache": "d1527c8f67ef9af357290475d4af4b0fab8f12e0",
    "actions/upload-artifact": "cf430e030ddbb5b0abf93d22962f4752f3646cd9",
}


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


def _make_stub_binary(directory: pathlib.Path, name: str, label: str, exit_code: int = 0) -> pathlib.Path:
    path = directory / name
    path.write_text(
        f'#!/bin/sh\nprintf "{label}|%s\\n" "$*"\nexit {exit_code}\n',
        encoding="utf-8",
    )
    path.chmod(path.stat().st_mode | stat.S_IXUSR)
    return path


def _make_fake_uname(directory: pathlib.Path, machine: str) -> pathlib.Path:
    path = directory / "uname"
    path.write_text(
        f'#!/bin/sh\nif [ "${{1:-}}" = "-m" ]; then echo "{machine}"; exit 0; fi\nexec /usr/bin/uname "$@"\n',
        encoding="utf-8",
    )
    path.chmod(path.stat().st_mode | stat.S_IXUSR)
    return path


def _bash_compare_report(latencies: dict[str, float], size_bytes: int) -> dict:
    return {
        "results": [
            {"key": key, "execute": {"median_ms": value}}
            for key, value in latencies.items()
        ],
        "sizes": {"execute": size_bytes},
    }


class CpuDetectionTests(unittest.TestCase):
    def test_detect_x86_64_levels_v1_through_v4(self) -> None:
        self.assertEqual(cpu_variants.detect_x86_64_level([]), "x86-64")
        self.assertEqual(cpu_variants.detect_x86_64_level(""), "x86-64")
        self.assertEqual(cpu_variants.detect_x86_64_level(cpu_variants.X86_64_V1_FLAGS), "x86-64")
        self.assertEqual(cpu_variants.detect_x86_64_level(cpu_variants.X86_64_V2_FLAGS), "x86-64-v2")
        self.assertEqual(cpu_variants.detect_x86_64_level(cpu_variants.X86_64_V3_FLAGS), "x86-64-v3")
        self.assertEqual(cpu_variants.detect_x86_64_level(cpu_variants.X86_64_V4_FLAGS), "x86-64-v4")
        # Accepts whitespace-delimited uppercase/mixed-case flag string.
        self.assertEqual(
            cpu_variants.detect_x86_64_level(" ".join(f.upper() for f in cpu_variants.X86_64_V3_FLAGS)),
            "x86-64-v3",
        )

    def test_detect_x86_64_missing_single_flag_falls_back_conservatively(self) -> None:
        for missing in ("cx16", "lahf_lm", "pni", "popcnt", "sse4_1", "sse4_2", "ssse3"):
            with self.subTest(level="v2", missing=missing):
                flags = set(cpu_variants.X86_64_V2_FLAGS) - {missing}
                self.assertEqual(cpu_variants.detect_x86_64_level(flags), "x86-64")

        for missing in ("abm", "avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "movbe", "xsave"):
            with self.subTest(level="v3", missing=missing):
                flags = set(cpu_variants.X86_64_V3_FLAGS) - {missing}
                self.assertEqual(cpu_variants.detect_x86_64_level(flags), "x86-64-v2")

        for missing in ("avx512bw", "avx512cd", "avx512dq", "avx512f", "avx512vl"):
            with self.subTest(level="v4", missing=missing):
                flags = set(cpu_variants.X86_64_V4_FLAGS) - {missing}
                self.assertEqual(cpu_variants.detect_x86_64_level(flags), "x86-64-v3")

    def test_parse_cpuinfo_intersects_heterogeneous_cores(self) -> None:
        v3 = " ".join(cpu_variants.X86_64_V3_FLAGS)
        v2 = " ".join(cpu_variants.X86_64_V2_FLAGS)
        cpuinfo = (
            f"processor\t: 0\nflags\t\t: {v3}\n\n"
            f"processor\t: 1\nflags\t\t: {v2}\n"
        )
        self.assertEqual(cpu_variants.detect_x86_64_level(cpuinfo), "x86-64-v2")

        n1 = " ".join(cpu_variants.AARCH64_NEOVERSE_N1_FLAGS)
        v82 = " ".join(cpu_variants.AARCH64_ARMV8_2_A_FLAGS)
        arm_cpuinfo = (
            f"processor\t: 0\nFeatures\t: {n1}\n\n"
            f"processor\t: 1\nFeatures\t: {v82}\n"
        )
        self.assertEqual(cpu_variants.detect_aarch64_level(arm_cpuinfo), "armv8.2-a")

    def test_detect_aarch64_levels(self) -> None:
        self.assertEqual(cpu_variants.detect_aarch64_level([]), "baseline")
        self.assertEqual(cpu_variants.detect_aarch64_level(cpu_variants.AARCH64_BASELINE_FLAGS), "baseline")
        self.assertEqual(cpu_variants.detect_aarch64_level(cpu_variants.AARCH64_ARMV8_2_A_FLAGS), "armv8.2-a")
        self.assertEqual(cpu_variants.detect_aarch64_level(cpu_variants.AARCH64_NEOVERSE_N1_FLAGS), "neoverse-n1")
        missing_dp = set(cpu_variants.AARCH64_NEOVERSE_N1_FLAGS) - {"asimddp"}
        self.assertEqual(cpu_variants.detect_aarch64_level(missing_dp), "armv8.2-a")
        missing_lse = set(cpu_variants.AARCH64_ARMV8_2_A_FLAGS) - {"atomics"}
        self.assertEqual(cpu_variants.detect_aarch64_level(missing_lse), "baseline")

    def test_detect_cpu_level_reads_file_and_handles_errors(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cpuinfo = pathlib.Path(tmp) / "cpuinfo"
            cpuinfo.write_text(
                "processor\t: 0\nflags\t\t: " + " ".join(cpu_variants.X86_64_V3_FLAGS) + "\n",
                encoding="utf-8",
            )
            res = cpu_variants.detect_cpu_level(cpuinfo, arch="x86_64")
            self.assertEqual(res["level"], "x86-64-v3")
            self.assertEqual(res["rustflags"], "-C target-cpu=x86-64-v3")
            self.assertFalse(res["fallback"])

            missing = cpu_variants.detect_cpu_level(pathlib.Path(tmp) / "nope", arch="x86_64")
            self.assertEqual(missing["level"], "x86-64")
            self.assertTrue(missing["fallback"])

            unknown = cpu_variants.detect_cpu_level(cpuinfo, arch="riscv64")
            self.assertFalse(unknown["supported_arch"])
            self.assertTrue(unknown["fallback"])


class RustflagsAndMatrixTests(unittest.TestCase):
    def test_generate_rustflags_exact_values(self) -> None:
        self.assertEqual(cpu_variants.generate_rustflags("x86-64", arch="x86_64"), "-C target-cpu=x86-64")
        self.assertEqual(cpu_variants.generate_rustflags("x86-64-v2", arch="x86_64"), "-C target-cpu=x86-64-v2")
        self.assertEqual(cpu_variants.generate_rustflags("x86-64-v3", arch="x86_64"), "-C target-cpu=x86-64-v3")
        self.assertEqual(cpu_variants.generate_rustflags("x86-64-v4", arch="x86_64"), "-C target-cpu=x86-64-v4")
        self.assertEqual(cpu_variants.generate_rustflags("baseline", arch="aarch64"), "-C target-cpu=generic")
        self.assertEqual(
            cpu_variants.generate_rustflags("armv8.2-a", arch="aarch64"),
            "-C target-cpu=generic -C target-feature=+v8.2a",
        )
        self.assertEqual(
            cpu_variants.generate_rustflags("neoverse-n1", arch="aarch64"),
            "-C target-cpu=neoverse-n1",
        )
        self.assertEqual(
            cpu_variants.generate_rustflags("x86-64-v3", extra_flags=["-C lto=thin"]),
            "-C target-cpu=x86-64-v3 -C lto=thin",
        )

    def test_generate_rustflags_rejects_native_and_unknown_levels(self) -> None:
        with self.assertRaises(ValueError):
            cpu_variants.generate_rustflags("x86-64", extra_flags=["-C target-cpu=native"])
        with self.assertRaises(ValueError):
            cpu_variants.generate_rustflags("x86-64", extra_flags=["-Ctarget-cpu=native"])
        with self.assertRaises(ValueError):
            cpu_variants.generate_rustflags("x86-64-v9")
        with self.assertRaises(ValueError):
            cpu_variants.generate_rustflags("x86-64-v3", arch="aarch64")

    def test_build_matrix_tiers(self) -> None:
        shippable = cpu_variants.build_matrix("all", include_experimental=False)
        names = [entry["name"] for entry in shippable]
        self.assertEqual(
            names,
            ["x86-64", "x86-64-v2", "x86-64-v3", "baseline", "armv8.2-a", "neoverse-n1"],
        )
        with_exp = cpu_variants.build_matrix("x86_64", include_experimental=True)
        self.assertIn("x86-64-v4", [entry["name"] for entry in with_exp])


class FallbackDispatchTests(unittest.TestCase):
    def test_select_variant_binary_fallback_chain(self) -> None:
        full = {
            "x86-64": "/bin/execute-x86-64",
            "x86-64-v2": "/bin/execute-x86-64-v2",
            "x86-64-v3": "/bin/execute-x86-64-v3",
        }
        self.assertEqual(cpu_variants.select_variant_binary(full, "x86-64-v4")[0], "x86-64-v3")
        self.assertEqual(cpu_variants.select_variant_binary(full, "x86-64-v3")[0], "x86-64-v3")
        self.assertEqual(cpu_variants.select_variant_binary(full, "x86-64-v2")[0], "x86-64-v2")
        self.assertEqual(cpu_variants.select_variant_binary(full, "x86-64")[0], "x86-64")
        self.assertEqual(cpu_variants.select_variant_binary(full, "unknown")[0], "x86-64")

        no_v3 = {"x86-64": "/bin/execute-x86-64", "x86-64-v2": "/bin/execute-x86-64-v2"}
        self.assertEqual(cpu_variants.select_variant_binary(no_v3, "x86-64-v3")[0], "x86-64-v2")

        only_base = {"x86-64": "/bin/execute-x86-64"}
        self.assertEqual(cpu_variants.select_variant_binary(only_base, "x86-64-v3")[0], "x86-64")

        with self.assertRaises(FileNotFoundError):
            cpu_variants.select_variant_binary({"x86-64-v3": "/bin/v3"}, "x86-64")

    def test_generated_x86_64_posix_wrapper_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            fake_bin = root / "fake-tools"
            fake_bin.mkdir()
            _make_fake_uname(fake_bin, "x86_64")

            cpuinfo = root / "cpuinfo"
            wrapper = cpu_variants.write_dispatch_wrapper(
                bin_dir / "execute",
                binary_basename="execute",
                arch="x86_64",
                cpuinfo_path=cpuinfo,
            )
            self.assertTrue(wrapper.stat().st_mode & stat.S_IXUSR)

            base = _make_stub_binary(bin_dir, "execute-x86-64", "v1")
            v2 = _make_stub_binary(bin_dir, "execute-x86-64-v2", "v2")
            v3 = _make_stub_binary(bin_dir, "execute-x86-64-v3", "v3", exit_code=42)

            env = dict(os.environ)
            env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"

            # v3 host -> picks v3, preserves argv and exit code.
            cpuinfo.write_text(
                "flags : " + " ".join(cpu_variants.X86_64_V3_FLAGS) + "\n",
                encoding="utf-8",
            )
            res = subprocess.run([str(wrapper), "run", "a.program"], env=env, capture_output=True, text=True)
            self.assertEqual(res.returncode, 42)
            self.assertEqual(res.stdout.strip(), "v3|run a.program")

            # Explicit baseline override forces v1 even on v3 host.
            override_env = dict(env, EXECUTE_CPU_VARIANT="baseline")
            res = subprocess.run([str(wrapper), "check"], env=override_env, capture_output=True, text=True)
            self.assertEqual(res.returncode, 0)
            self.assertEqual(res.stdout.strip(), "v1|check")

            # Heterogeneous cores (v3 + v2) -> safely picks v2.
            cpuinfo.write_text(
                "flags : " + " ".join(cpu_variants.X86_64_V3_FLAGS) + "\n"
                "flags : " + " ".join(cpu_variants.X86_64_V2_FLAGS) + "\n",
                encoding="utf-8",
            )
            res = subprocess.run([str(wrapper), "hi"], env=env, capture_output=True, text=True)
            self.assertEqual(res.stdout.strip(), "v2|hi")

            # Missing v3 binary on v3 host -> falls back to v2.
            v3.unlink()
            cpuinfo.write_text(
                "flags : " + " ".join(cpu_variants.X86_64_V3_FLAGS) + "\n",
                encoding="utf-8",
            )
            res = subprocess.run([str(wrapper), "fb"], env=env, capture_output=True, text=True)
            self.assertEqual(res.stdout.strip(), "v2|fb")

            # Missing v2 too -> falls back to baseline.
            v2.unlink()
            res = subprocess.run([str(wrapper), "fb2"], env=env, capture_output=True, text=True)
            self.assertEqual(res.stdout.strip(), "v1|fb2")

            # Missing /proc/cpuinfo -> falls back to baseline cleanly.
            cpuinfo.unlink()
            res = subprocess.run([str(wrapper), "nocpu"], env=env, capture_output=True, text=True)
            self.assertEqual(res.stdout.strip(), "v1|nocpu")

            # Arch mismatch -> falls back to baseline cleanly.
            _make_fake_uname(fake_bin, "aarch64")
            _make_stub_binary(bin_dir, "execute-x86-64-v3", "v3")
            cpuinfo.write_text(
                "flags : " + " ".join(cpu_variants.X86_64_V3_FLAGS) + "\n",
                encoding="utf-8",
            )
            res = subprocess.run([str(wrapper), "mismatch"], env=env, capture_output=True, text=True)
            self.assertEqual(res.stdout.strip(), "v1|mismatch")

            # Missing baseline and unsupported arch -> exit 127.
            base.unlink()
            res = subprocess.run([str(wrapper)], env=env, capture_output=True, text=True)
            self.assertEqual(res.returncode, 127)
            self.assertIn("no executable execute binary", res.stderr)

    def test_generated_aarch64_posix_wrapper_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            fake_bin = root / "fake-tools"
            fake_bin.mkdir()
            _make_fake_uname(fake_bin, "aarch64")
            cpuinfo = root / "cpuinfo"
            wrapper = cpu_variants.write_dispatch_wrapper(
                bin_dir / "execute",
                binary_basename="execute",
                arch="aarch64",
                cpuinfo_path=cpuinfo,
            )
            _make_stub_binary(bin_dir, "execute-baseline", "arm-base")
            _make_stub_binary(bin_dir, "execute-armv8.2-a", "arm-v82")
            _make_stub_binary(bin_dir, "execute-neoverse-n1", "arm-n1")
            env = dict(os.environ)
            env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"

            cpuinfo.write_text(
                "Features : " + " ".join(cpu_variants.AARCH64_NEOVERSE_N1_FLAGS) + "\n",
                encoding="utf-8",
            )
            res = subprocess.run([str(wrapper), "go"], env=env, capture_output=True, text=True)
            self.assertEqual(res.stdout.strip(), "arm-n1|go")

            cpuinfo.write_text(
                "Features : " + " ".join(cpu_variants.AARCH64_ARMV8_2_A_FLAGS) + "\n",
                encoding="utf-8",
            )
            res = subprocess.run([str(wrapper), "go"], env=env, capture_output=True, text=True)
            self.assertEqual(res.stdout.strip(), "arm-v82|go")

            cpuinfo.write_text(
                "Features : " + " ".join(cpu_variants.AARCH64_BASELINE_FLAGS) + "\n",
                encoding="utf-8",
            )
            res = subprocess.run([str(wrapper), "go"], env=env, capture_output=True, text=True)
            self.assertEqual(res.stdout.strip(), "arm-base|go")


class EvaluationAndCliTests(unittest.TestCase):
    def test_evaluate_variants_thresholds_paired_and_recommendation(self) -> None:
        baseline = _bash_compare_report({"text_upper": 100.0, "json_get": 200.0}, 1_000_000)
        candidates = {
            "x86-64-v2": _bash_compare_report({"text_upper": 97.0, "json_get": 194.0}, 1_010_000),  # 3% -> reject
            "x86-64-v3": _bash_compare_report({"text_upper": 92.0, "json_get": 184.0}, 1_050_000),  # 8%, +5% size -> adopt
            "x86-64-v4": _bash_compare_report({"text_upper": 85.0, "json_get": 170.0}, 1_100_001),  # >10% size -> reject
        }
        report = cpu_variants.evaluate_variants(
            baseline,
            candidates,
            min_speedup_pct=5.0,
            max_size_growth_pct=10.0,
            baseline_label="x86-64",
        )
        self.assertEqual(report["recommended_variant"], "x86-64-v3")
        self.assertEqual(report["summary"], {"total": 3, "adopted": 1, "rejected": 2, "inconclusive": 0})
        self.assertEqual(report["variants"]["x86-64-v2"]["decision"], "reject")
        self.assertEqual(report["variants"]["x86-64-v3"]["decision"], "adopt")
        self.assertEqual(report["variants"]["x86-64-v4"]["decision"], "reject")
        self.assertFalse(report["variants"]["x86-64-v4"]["size"]["meets_threshold"])

        # Paired delta takes precedence over raw medians.
        paired = {
            "x86-64-v2": {
                "results": {
                    "text_upper": {"paired_delta_pct_median": -6.0},
                    "json_get": {"paired_delta_pct_median": -5.0},
                }
            }
        }
        paired_report = cpu_variants.evaluate_variants(
            baseline,
            {"x86-64-v2": candidates["x86-64-v2"]},
            paired_reports=paired,
        )
        v2 = paired_report["variants"]["x86-64-v2"]
        self.assertEqual(v2["decision"], "adopt")
        self.assertEqual(v2["latency"]["scenarios"]["text_upper"]["source"], "paired")
        self.assertEqual(v2["latency"]["median_speedup_pct"], 5.5)

        # Inconclusive when scenarios do not overlap.
        inc = cpu_variants.evaluate_variants(
            {"latencies": {"a": 10.0}, "size_bytes": 100},
            {"v2": {"latencies": {"b": 8.0}, "size_bytes": 100}},
        )
        self.assertEqual(inc["variants"]["v2"]["decision"], "inconclusive")
        self.assertIsNone(inc["recommended_variant"])

        md = cpu_variants.render_markdown_summary(report)
        self.assertIn("`x86-64-v3`", md)
        self.assertIn("`ADOPT`", md)

    def test_evaluate_variants_rejects_invalid_inputs(self) -> None:
        with self.assertRaises(ValueError):
            cpu_variants.evaluate_variants({"latencies": {"a": 10.0}, "size_bytes": 0}, {})
        with self.assertRaises(ValueError):
            cpu_variants.evaluate_variants(
                {"latencies": {"a": 10.0}, "size_bytes": 100},
                {"v2": {"latencies": {"a": 9.0}, "size_bytes": 0}},
            )
        with self.assertRaises(ValueError):
            cpu_variants.evaluate_variants(
                {"latencies": {"a": 10.0}, "size_bytes": 100},
                {},
                min_speedup_pct=-1.0,
            )

    def test_cli_round_trip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            rf_res = subprocess.run(
                [sys.executable, str(TOOL_PATH), "rustflags", "--arch", "x86_64", "--level", "x86-64-v3"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rf_res.returncode, 0, rf_res.stderr)
            self.assertEqual(rf_res.stdout.strip(), "-C target-cpu=x86-64-v3")

            mat_res = subprocess.run(
                [sys.executable, str(TOOL_PATH), "matrix", "--arch", "x86_64"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(mat_res.returncode, 0, mat_res.stderr)
            mat = json.loads(mat_res.stdout)
            self.assertEqual([e["name"] for e in mat["entries"]], ["x86-64", "x86-64-v2", "x86-64-v3"])

            base_json = root / "base.json"
            v3_json = root / "v3.json"
            out_json = root / "decision.json"
            summary_md = root / "summary.md"
            base_json.write_text(json.dumps(_bash_compare_report({"text_upper": 10.0}, 1000)), encoding="utf-8")
            v3_json.write_text(json.dumps(_bash_compare_report({"text_upper": 9.0}, 1050)), encoding="utf-8")

            eval_res = subprocess.run(
                [
                    sys.executable,
                    str(TOOL_PATH),
                    "evaluate",
                    "--baseline-json",
                    str(base_json),
                    "--candidate",
                    f"x86-64-v3={v3_json}",
                    "--json-out",
                    str(out_json),
                    "--summary-out",
                    str(summary_md),
                    "--require-adopt",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(eval_res.returncode, 0, eval_res.stderr + eval_res.stdout)
            self.assertEqual(json.loads(out_json.read_text())["recommended_variant"], "x86-64-v3")
            self.assertIn("`x86-64-v3`", summary_md.read_text())

            # Slow candidate with --require-adopt exits 1.
            v3_json.write_text(json.dumps(_bash_compare_report({"text_upper": 9.9}, 1050)), encoding="utf-8")
            fail_res = subprocess.run(
                [
                    sys.executable,
                    str(TOOL_PATH),
                    "evaluate",
                    "--baseline-json",
                    str(base_json),
                    "--candidate",
                    f"x86-64-v3={v3_json}",
                    "--require-adopt",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(fail_res.returncode, 1)


class WorkflowValidationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflow = _load_workflow_via_ruby(WORKFLOW_PATH)

    def test_workflow_preserves_existing_jobs_and_adds_cpu_variants(self) -> None:
        self.assertEqual(self.workflow.get("permissions"), {"contents": "read"})
        jobs = self.workflow.get("jobs", {})
        for expected in ("static-pie", "cpu-tiers", "pgo", "bolt", "cpu-variants"):
            self.assertIn(expected, jobs)
        self.assertIs(jobs["bolt"].get("continue-on-error"), True)
        self.assertIs(jobs["cpu-variants"].get("continue-on-error"), True)

        cv_runs = "\n".join(step.get("run", "") for step in jobs["cpu-variants"]["steps"])
        self.assertIn("tools/cpu_variants.py detect", cv_runs)
        self.assertIn("tools/cpu_variants.py rustflags", cv_runs)
        self.assertIn("tools/cpu_variants.py wrapper", cv_runs)
        self.assertIn("tools/cpu_variants.py evaluate", cv_runs)
        self.assertIn("EXECUTE_CPU_VARIANT=baseline", cv_runs)
        self.assertIn("GITHUB_STEP_SUMMARY", cv_runs)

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
        self.assertGreaterEqual(checked, 16)


if __name__ == "__main__":
    unittest.main()
