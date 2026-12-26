#!/usr/bin/env python3
"""Regression checks for the cross-platform CI feature matrix."""

from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[1]
FEATURES = ("graph", "screens", "records", "tooling", "module-tools", "agent-advisory", "model",
            "tui", "desktop", "dap", "remote", "live", "lsp")
NON_PRODUCT_FEATURES = frozenset({"default", "full", "failpoints", "fuzzing", "test-fixtures"})
BUDGET_FILES = (
    "tools/linux-binary-budget.json",
    "tools/linux-minimal-binary-budget.json",
    "tools/linux-min-musl-budget.json",
)


def parse_product_features(manifest_text: str) -> set[str]:
    match = re.search(r"(?ms)^\[features\]\s*$\n(.*?)(?=^\[|\Z)", manifest_text)
    if not match:
        raise AssertionError("Cargo.toml is missing [features]")
    features = set()
    for line in match.group(1).splitlines():
        entry = re.match(r"^([A-Za-z0-9_-]+)\s*=", line.strip())
        if entry and entry.group(1) not in NON_PRODUCT_FEATURES:
            features.add(entry.group(1))
    return features


class FeatureMatrixTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        ci_file = pathlib.Path(os.environ.get("LANE_W3_CI_FILE", ROOT / ".github/workflows/ci.yml"))
        cls.workflow = ci_file.read_text(encoding="utf-8")

    def test_every_feature_combination_is_linted_on_linux_and_windows(self) -> None:
        manifest_path = pathlib.Path(os.environ.get("FEATURE_MATRIX_MANIFEST", ROOT / "Cargo.toml"))
        cargo_features = parse_product_features(manifest_path.read_text(encoding="utf-8"))
        self.assertEqual(cargo_features, set(FEATURES))
        self.assertIn("feature-matrix:", self.workflow)
        self.assertIn("os: [ubuntu-24.04, windows-2022]", self.workflow)
        self.assertIn('"--no-default-features" \\', self.workflow)
        self.assertIn("cargo clippy --locked $args --all-targets -- -D warnings", self.workflow)
        for feature in sorted(cargo_features):
            with self.subTest(feature=feature):
                self.assertIn(f'"--no-default-features --features {feature}"', self.workflow)

    def test_every_feature_is_tested_standalone_on_linux_and_windows(self) -> None:
        manifest_path = pathlib.Path(os.environ.get("FEATURE_MATRIX_MANIFEST", ROOT / "Cargo.toml"))
        cargo_features = parse_product_features(manifest_path.read_text(encoding="utf-8"))
        matrix = self.workflow.split("  feature-matrix:\n", maxsplit=1)[1].split("  workflows:\n", maxsplit=1)[0]
        self.assertIn("name: Test every optional feature standalone", matrix)
        self.assertIn("cargo test --locked --no-default-features --features model --lib --tests", matrix)
        self.assertIn('cargo test --locked --no-default-features --features "$feature" --lib', matrix)
        self.assertIn('cargo test --locked --no-default-features --features "$feature" --test "$test_name"', matrix)

        step = matrix.split("name: Test every optional feature standalone", maxsplit=1)[1]
        step = step.split("- name:", maxsplit=1)[0]
        lib_loop = step.split("for feature in ", maxsplit=1)[1].split("; do", maxsplit=1)[0]
        lib_features = set(re.findall(r"[A-Za-z0-9_-]+", lib_loop.replace("\\", " ")))
        spec_loop = step.split("for spec in ", maxsplit=1)[1].split("; do", maxsplit=1)[0]
        targeted_features = {
            item.split(":", maxsplit=1)[0]
            for item in re.findall(r'"([^"]+:[^"]+)"', spec_loop)
        }
        for feature in sorted(cargo_features):
            with self.subTest(feature=feature):
                if feature == "model":
                    self.assertIn("cargo test --locked --no-default-features --features model --test model_env_minimize", matrix)
                else:
                    self.assertIn(feature, lib_features, f"{feature} missing from standalone --lib test loop")
                    self.assertIn(feature, targeted_features, f"{feature} missing from standalone targeted --test loop")

    def test_binary_size_budgets_are_valid_and_enforced_in_ci(self) -> None:
        budgets: dict[str, int] = {}
        for rel_path in BUDGET_FILES:
            budget_path = ROOT / rel_path
            with self.subTest(budget=rel_path):
                self.assertTrue(budget_path.is_file(), f"missing budget file {rel_path}")
                data = json.loads(budget_path.read_text(encoding="utf-8"))
                self.assertIsInstance(data, dict)
                self.assertEqual(set(data.keys()), {"max_bytes", "note"})
                max_bytes = data["max_bytes"]
                self.assertIsInstance(max_bytes, int)
                self.assertNotIsInstance(max_bytes, bool)
                self.assertGreater(max_bytes, 0)
                note = data["note"]
                self.assertIsInstance(note, str)
                self.assertTrue(note.strip())
                budgets[rel_path] = max_bytes
                self.assertRegex(
                    self.workflow,
                    rf"python3 tools/check_binary_size\.py \S+ {re.escape(rel_path)}",
                )

        self.assertLessEqual(
            budgets["tools/linux-min-musl-budget.json"],
            budgets["tools/linux-minimal-binary-budget.json"],
        )
        self.assertLessEqual(
            budgets["tools/linux-minimal-binary-budget.json"],
            budgets["tools/linux-binary-budget.json"],
        )
        self.assertIn(
            'cargo build --locked --profile min --bin execute --no-default-features --target "$musl"',
            self.workflow,
        )

    def test_core_and_default_are_tested_on_both_platforms(self) -> None:
        self.assertIn("cargo test --locked --no-default-features --features test-fixtures --lib --tests", self.workflow)
        self.assertIn("cargo test --locked --features test-fixtures --lib --tests", self.workflow)

    def test_model_only_helper_build_and_environment_are_checked(self) -> None:
        self.assertIn("cargo test --locked --no-default-features --features model --test model_env_minimize", self.workflow)

    def test_standalone_model_feature_is_tested_without_remote(self) -> None:
        self.assertIn("cargo test --locked --no-default-features --features model --lib --tests", self.workflow)

    def test_private_answers_integration_tests_run_on_both_windows_targets(self) -> None:
        windows = self.workflow.split("  windows:\n", maxsplit=1)[1]
        self.assertIn("target: x86_64-pc-windows-msvc", windows)
        self.assertIn("target: aarch64-pc-windows-msvc", windows)
        command = next(
            line for line in windows.splitlines()
            if "cargo test --locked --target ${{ matrix.target }}" in line
            and "--test windows_native" in line
        )
        self.assertIn("--test prompt_inputs", command)
        self.assertIn("--test child_env_minimize_windows", command)

    def test_repair_from_record_portable_acceptance_runs_on_both_windows_targets(self) -> None:
        windows = self.workflow.split("  windows:\n", maxsplit=1)[1]
        self.assertIn("target: x86_64-pc-windows-msvc", windows)
        self.assertIn("target: aarch64-pc-windows-msvc", windows)
        commands = [
            line for line in windows.splitlines()
            if "cargo test --locked --target ${{ matrix.target }}" in line
            and "--test repair_from_record" in line
        ]
        portable = [
            command for command in commands
            if "recorded_failure_repairs_and_resumes_without_repeating_completed_effects_portable" in command
        ]
        oversize = [
            command for command in commands
            if "repair_and_resume_refuse_an_oversize_executable_without_rerunning" in command
        ]
        self.assertTrue(portable, "portable repair/resume acceptance is missing from native Windows CI")
        self.assertTrue(oversize, "oversize fail-closed acceptance is missing from native Windows CI")
        for command in portable + oversize:
            with self.subTest(command=command):
                self.assertIn("--features full,test-fixtures", command)

    def test_windows_service_answers_privacy_regression_requires_tooling_and_runs_in_ci(self) -> None:
        source = (ROOT / "tests/lane_w1_regressions.rs").read_text(encoding="utf-8")
        self.assertRegex(
            source,
            r'(?s)#\[cfg\(all\(windows,\s*feature\s*=\s*"tooling"\)\)\]\s*#\[test\]\s*fn\s+service_generate_accepts_answers_option_and_rejects_nonprivate_acl',
        )
        windows = self.workflow.split("  windows:\n", maxsplit=1)[1]
        command = next(
            line for line in windows.splitlines()
            if "cargo test --locked --target ${{ matrix.target }}" in line
            and "--test lane_w1_regressions" in line
        )
        self.assertIn("--features full,test-fixtures", command)
        self.assertIn("private Windows DACL", source)

    def test_handoff_kill_acceptance_runs_on_both_windows_targets(self) -> None:
        source = (ROOT / "tests/lane_o_handoff.rs").read_text(encoding="utf-8")
        self.assertIn("hand_over_kill_ends_the_handed_over_child", source)
        self.assertIn("descendant", source)
        windows = self.workflow.split("  windows:\n", maxsplit=1)[1]
        self.assertIn("target: x86_64-pc-windows-msvc", windows)
        self.assertIn("target: aarch64-pc-windows-msvc", windows)
        command = next(
            line for line in windows.splitlines()
            if "cargo test --locked --target ${{ matrix.target }}" in line
            and "--test windows_native" in line
        )
        self.assertIn("--features full,test-fixtures", command)
        self.assertIn("--test lane_o_handoff", command)

    def test_windows_native_optional_feature_tests_are_gated(self) -> None:
        source = (ROOT / "tests/windows_native.rs").read_text(encoding="utf-8")
        self.assertRegex(
            source,
            r'(?s)#\[test\]\s*#\[cfg\(all\(feature\s*=\s*"screens",\s*feature\s*=\s*"model"\)\)\]\s*fn\s+headless_widgets_and_bundled_model_helper_are_native',
        )
        self.assertRegex(
            source,
            r'(?s)#\[test\]\s*#\[cfg\(feature\s*=\s*"live"\)\]\s*fn\s+owner_checked_named_pipe_supports_live_crud_execution_and_shutdown',
        )

    def test_full_feature_windows_ci_still_executes_gated_native_tests(self) -> None:
        windows = self.workflow.split("  windows:\n", maxsplit=1)[1]
        command = next(
            line for line in windows.splitlines()
            if "cargo test --locked --target ${{ matrix.target }}" in line
            and "--test windows_native" in line
        )
        self.assertIn("--features full,test-fixtures", command)
        manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        section = re.search(
            r'(?m)^\[\[test\]\]\s*$\s*^name\s*=\s*"windows_native"\s*$\s*^required-features\s*=\s*\[(.*?)\]',
            manifest,
        )
        self.assertIsNotNone(section)
        self.assertEqual(set(re.findall(r'"([^"]+)"', section.group(1))), {"test-fixtures"})
        matrix_commands = [
            line.strip()
            for line in self.workflow.splitlines()
            if line.strip().startswith("cargo test --locked")
            and "--features test-fixtures --lib --tests" in line
        ]
        self.assertEqual(len(matrix_commands), 2)
        for matrix_command in matrix_commands:
            self.assertNotIn("full", matrix_command)

    def test_fixture_is_test_only_and_built_for_ci(self) -> None:
        manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        full = re.search(r'(?m)^full\s*=\s*\[(.*?)\]', manifest)
        self.assertIsNotNone(full)
        self.assertNotIn('"test-fixtures"', full.group(1))
        nightly = (ROOT / ".github/workflows/flaky.yml").read_text(encoding="utf-8")
        self.assertIn("cargo nextest archive --locked --release --features full,test-fixtures", nightly)
        self.assertIn("cargo build --locked --release --features full,test-fixtures --bins", nightly)
        self.assertIn("target/release/native-fixture*", nightly)
        self.assertIn("--release --features full,test-fixtures --bins", self.workflow)
        self.assertIn("--release --features full,test-fixtures --lib", self.workflow)
        makefile = (ROOT / "Makefile").read_text(encoding="utf-8")
        self.assertIn("test --locked --features full,test-fixtures --release", makefile)

    def test_helper_and_subcommand_requirements(self) -> None:
        manifest_path = pathlib.Path(os.environ.get("FEATURE_MATRIX_MANIFEST", ROOT / "Cargo.toml"))
        manifest = manifest_path.read_text(encoding="utf-8")
        requirements = {}
        for section in re.split(r"(?m)^\[\[test\]\]\s*$", manifest)[1:]:
            section = re.split(r"(?m)^\[", section, maxsplit=1)[0]
            name = re.search(r'(?m)^name\s*=\s*"([^"]+)"', section)
            features = re.search(r'(?ms)^required-features\s*=\s*\[(.*?)\]', section)
            if name:
                requirements[name.group(1)] = set(re.findall(r'"([^"]+)"', features.group(1))) if features else set()
        for path in (ROOT / "tests").glob("*.rs"):
            source = path.read_text(encoding="utf-8")
            needed = set()
            if 'CARGO_BIN_EXE_execute-model' in source:
                needed.add("model")
            if 'CARGO_BIN_EXE_native-fixture' in source:
                needed.add("test-fixtures")
            if re.search(r'"checkpoint"\s*,\s*"status"|"--what-if"|"--confirm"|"explain"', source):
                # Only dedicated advisory suites need this requirement; other tests
                # may deliberately check behavior when the feature is disabled.
                if (path.name.startswith("agent_") or path.name == "what_if_confirm.rs"
                        or path.name in {"gate_effects.rs", "graph_checkpoint_cli.rs",
                                         "checkpoint_resolve_elements.rs"}):
                    needed.add("agent-advisory")
            with self.subTest(test=path.name):
                self.assertFalse(needed - requirements.get(path.stem, set()),
                                 f"{path.name} missing required-features: {needed - requirements.get(path.stem, set())}")
            self.assertNotRegex(source, r'examples[/\\]native-fixture|join\("examples"\)\s*\.join\(name\)',
                                f"{path.name} must use the Cargo fixture binary")

    def test_arch_desktop_image_requires_an_independently_supplied_digest(self) -> None:
        workflow_path = pathlib.Path(
            os.environ.get("LANE_W3_DESKTOP_WORKFLOW", ROOT / ".github/workflows/desktop-live-acceptance.yml")
        )
        workflow = workflow_path.read_text(encoding="utf-8")
        script = ROOT / "tools/desktop_ci/verify_image_sha256.py"
        self.assertIn("arch_image_sha256:", workflow)
        self.assertIn("ARCH_IMAGE_SHA256: ${{ inputs.arch_image_sha256 }}", workflow)
        with tempfile.TemporaryDirectory() as directory:
            image = pathlib.Path(directory) / "image.raw"
            image.write_bytes(b"trusted fixture image")
            expected = hashlib.sha256(image.read_bytes()).hexdigest()
            valid = subprocess.run(
                [sys.executable, str(script), str(image), expected], capture_output=True, text=True, check=False
            )
            mismatch = subprocess.run(
                [sys.executable, str(script), str(image), "0" * 64], capture_output=True, text=True, check=False
            )
            missing = subprocess.run(
                [sys.executable, str(script), str(image), ""], capture_output=True, text=True, check=False
            )
        self.assertEqual(valid.returncode, 0, valid.stderr)
        self.assertEqual(mismatch.returncode, 1)
        self.assertEqual(missing.returncode, 1)


if __name__ == "__main__":
    unittest.main()
