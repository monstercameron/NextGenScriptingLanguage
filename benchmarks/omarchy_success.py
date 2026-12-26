#!/usr/bin/env python3
"""Paired saved-baseline/current-source Omarchy success-path harness.

This harness reuses the owned differential fixtures in tests/omarchy_rewrites.
Each side must first pass its existing Bash oracle and side-effect assertions;
then old/new Execute output, status and stderr must match exactly. Only the
selected Execute subprocess is timed. This wrapper never invokes Cargo.
"""
from __future__ import annotations

import argparse
import base64
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import platform
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable


ROOT = Path(__file__).resolve().parents[1]
BENCHMARKS = ROOT / "benchmarks"
BASELINE_REVISION = "8eec22985a786c1b67abe6dc4b88849b4a4e6f85"
BASELINE_EXECUTE_SHA256 = "5fc6302cd1795600c237ec718da41ffbd89a53a20e174588769188ffc4a5a502"
DEFAULT_BASELINE = Path(
    "/Users/earlcameron/Documents/Codex/2026-10-14/fi/work/contract-refinement-baseline"
)
DEFAULT_SAMPLES = 25
DEFAULT_WARMUPS = 6


SCENARIOS: list[dict[str, str]] = [
    {
        "id": "01-notification-time",
        "module": "test_01_notification_time.py",
        "test_class": "NotificationTimeTests",
        "fixture": "test_success",
        "assertions": "Exact successful output/status and recorded date/notification argv; owned HOME and Omarchy trees remain unchanged.",
    },
    {
        "id": "02-theme-current",
        "module": "test_02_theme_current.py",
        "test_class": "ThemeCurrentTests",
        "fixture": "ordinary oracle case",
        "assertions": "Exact Bash stdout/status/stderr and native sed argv on the host dialect; shell-looking file contents do not execute.",
    },
    {
        "id": "03-update-analyze-logs",
        "module": "test_03_update_logs.py",
        "test_class": "UpdateLogRewriteTests",
        "fixture": "success.log: update and success markers",
        "assertions": "Exact successful output/status/stderr and grep argv; source log and owned HOME remain unchanged.",
    },
    {
        "id": "04-power-present",
        "module": "test_04_power_present.py",
        "test_class": "PowerPresentTests",
        "fixture": "one online AC supply",
        "assertions": "Successful status/output and unchanged owned fake-sysfs tree compared with Bash.",
    },
    {
        "id": "05-theme-set-browser",
        "module": "test_05_browser_theme.py",
        "test_class": "BrowserThemeRewrite",
        "fixture": "valid RGB theme and successful policy utility",
        "assertions": "Exact Bash output/status/stderr, command argv and owned HOME files.",
    },
    {
        "id": "06-default-browser",
        "module": "test_06_default_browser.py",
        "test_class": "DefaultBrowserTests",
        "fixture": "known Firefox query",
        "assertions": "Exact successful output/status, XDG command trace, browser state, notifications and owned HOME.",
    },
    {
        "id": "07-workspace-layout-toggle",
        "module": "test_07_workspace_layout.py",
        "test_class": "WorkspaceLayoutTests",
        "fixture": "dwindle to scrolling success",
        "assertions": "Exact successful status/output, compositor argv and resulting Lua file/tree compared with Bash.",
    },
    {
        "id": "08-webapp-remove",
        "module": "test_08_webapp_remove.py",
        "test_class": "WebappRemoveTests",
        "fixture": "remove nested Space App launcher",
        "assertions": "Exact successful status/output, native command trace and complete owned HOME removal snapshot.",
    },
    {
        "id": "09-audio-output-volume",
        "module": "test_09_audio_volume.py",
        "test_class": "AudioVolumeTests",
        "fixture": "successful default raise from 50 to 55 percent",
        "assertions": "Exact successful status/output, pactl/OSD argv and runtime-file state compared with Bash.",
    },
    {
        "id": "10-theme-set-vscode",
        "module": "test_10_vscode_theme.py",
        "test_class": "VSCodeThemeRewrite",
        "fixture": "no installed editors",
        "assertions": "Exact successful no-op status/output, command order and owned HOME snapshot; JSONC edit divergences are outside this timing set.",
    },
]
_MODULES: dict[tuple[str, str], Any] = {}
_SETUP_CLASSES: set[tuple[str, str]] = set()
LEGACY_CATALOG_MANIFEST = {
    "name": "omarchy.benchmark.legacy-catalog",
    "binary": "unused-benchmark-entry",
    "arguments": [{"literal": "not-invoked"}],
}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def load_bash_compare() -> Any:
    """Load shared timing, percentile, paired-stats, and host helpers from tools/bash_compare.py."""
    module_name = "execute_tools_bash_compare"
    existing = sys.modules.get(module_name)
    if existing is not None:
        return existing
    module_path = ROOT / "tools" / "bash_compare.py"
    spec = importlib.util.spec_from_file_location(module_name, module_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot import shared helpers from {module_path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module
    spec.loader.exec_module(module)
    return module


def percentile_nearest_rank(samples: list[int], percentile: float) -> int:
    return int(load_bash_compare().percentile_nearest_rank(samples, percentile))


def summarize(samples: list[int]) -> dict[str, int | float]:
    if not samples:
        raise ValueError("summary requires at least one sample")
    return {
        "sample_count": len(samples),
        "median_ns": statistics.median(samples),
        "p95_nearest_rank_ns": percentile_nearest_rank(samples, 0.95),
        "minimum_ns": min(samples),
        "maximum_ns": max(samples),
    }


def interleaved_order(round_index: int) -> tuple[str, str]:
    return ("baseline", "candidate") if round_index % 2 == 0 else ("candidate", "baseline")


def validate_report_path(path: Path, benchmark_directory: Path = BENCHMARKS) -> Path:
    directory = benchmark_directory.resolve()
    candidate = path if path.is_absolute() else Path.cwd() / path
    candidate = candidate.absolute()
    if candidate.parent.resolve() != directory:
        raise ValueError(f"report must be saved directly under {directory}")
    if not candidate.name.startswith("omarchy-success-") or not candidate.name.endswith(".json"):
        raise ValueError("report name must match omarchy-success-*.json")
    if candidate.exists() or candidate.is_symlink():
        raise FileExistsError(f"refusing to overwrite report: {candidate}")
    return candidate


def _verify_executable(path: Path, label: str) -> Path:
    resolved = path.expanduser().resolve(strict=True)
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise ValueError(f"{label} must be an executable regular file: {resolved}")
    return resolved


def verify_baseline(directory: Path) -> dict[str, Any]:
    root = directory.expanduser().resolve(strict=True)
    if not root.is_dir():
        raise ValueError(f"baseline directory is not a directory: {root}")
    receipt_path = root / "receipt.json"
    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    if receipt.get("revision") != BASELINE_REVISION:
        raise ValueError("saved baseline receipt has an unexpected source revision")
    files = receipt.get("files")
    if not isinstance(files, dict):
        raise ValueError("saved baseline receipt has no file hash map")
    programs = {name: digest for name, digest in files.items() if name.endswith(".program")}
    if len(programs) != 10:
        raise ValueError("saved baseline receipt must pin all ten Omarchy programs")
    baseline_binary = _verify_executable(root / "execute", "saved baseline Execute binary")
    baseline_hash = sha256_file(baseline_binary)
    if baseline_hash != BASELINE_EXECUTE_SHA256:
        raise ValueError("saved baseline Execute binary does not match its preserved review hash")
    for name, expected in files.items():
        source = root / name
        if not source.is_file() or sha256_file(source) != expected:
            raise ValueError(f"saved baseline receipt artifact changed or is missing: {name}")
    return {
        "directory": str(root),
        "revision": receipt["revision"],
        "receipt_sha256": sha256_file(receipt_path),
        "execute": {"path": str(baseline_binary), "sha256": baseline_hash},
        "programs": {name: {"sha256": value} for name, value in sorted(programs.items())},
    }


def _current_programs() -> dict[str, Path]:
    programs = sorted((ROOT / "examples/omarchy-rewrites").glob("*.program"))
    if len(programs) != 10:
        raise ValueError("current Omarchy source must contain exactly ten pinned programs")
    by_name = {path.name: path for path in programs}
    return by_name


def _source_files(baseline: Path) -> list[Path]:
    paths = [ROOT / "Cargo.toml", ROOT / "Cargo.lock"]
    paths.extend((ROOT / "src").rglob("*.rs"))
    paths.extend((ROOT / "examples/omarchy-rewrites").glob("*.program"))
    paths.extend((ROOT / "manifests").glob("omarchy*.json"))
    paths.extend((ROOT / "tests/omarchy_rewrites").glob("test_*.py"))
    paths.extend((ROOT / "tests/fixtures/omarchy-rewrites").rglob("*"))
    paths.extend([ROOT / "benchmarks/omarchy_success.py"])
    paths.extend(baseline.glob("*.program"))
    paths.append(baseline / "receipt.json")
    return sorted(path for path in set(paths) if path.is_file())


def source_hashes(baseline: Path) -> dict[str, str]:
    results: dict[str, str] = {}
    for path in _source_files(baseline):
        try:
            name = path.relative_to(ROOT).as_posix()
        except ValueError:
            name = "saved-baseline/" + path.name
        results[name] = sha256_file(path)
    return results


def combined_source_hash(files: dict[str, str]) -> str:
    digest = hashlib.sha256()
    for name, content_hash in sorted(files.items()):
        digest.update(name.encode("utf-8"))
        digest.update(b"\0")
        digest.update(content_hash.encode("ascii"))
        digest.update(b"\n")
    return digest.hexdigest()


def make_legacy_catalog(root: Path) -> tuple[Path, str]:
    """Create the tiny pre-contract catalog needed by the preserved binary.

    The saved baseline programs use direct quoted commands, while the current
    acceptance fixtures pass a manifest directory to both binaries. Its new
    v1 manifests are intentionally not parseable by the older binary, so the
    baseline gets one inert legacy-shaped entry and the candidate gets the
    real current catalog.
    """
    manifest_dir = root / "manifests"
    manifest_dir.mkdir(parents=True, exist_ok=True)
    payload = (json.dumps(LEGACY_CATALOG_MANIFEST, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")
    (manifest_dir / "legacy-catalog.json").write_bytes(payload)
    return manifest_dir, hashlib.sha256(payload).hexdigest()


def legacy_catalog_sha256() -> str:
    payload = (json.dumps(LEGACY_CATALOG_MANIFEST, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def _load_module(path: Path, identifier: str) -> Any:
    spec = importlib.util.spec_from_file_location(identifier, path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot import owned differential fixture: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[identifier] = module
    spec.loader.exec_module(module)
    return module


def _set_target_globals(module: Any, binary: Path, program: Path) -> None:
    module.PROGRAM = program
    if hasattr(module, "EXECUTE"):
        module.EXECUTE = binary
    if hasattr(module, "BINARY"):
        module.BINARY = binary


def _prepare_fixture(scenario: dict[str, str], side: str, binary: Path, program: Path, evidence: Path) -> tuple[Any, Any]:
    key = (scenario["id"], side)
    module = _MODULES.get(key)
    if module is None:
        module_path = ROOT / "tests/omarchy_rewrites" / scenario["module"]
        identifier = f"omarchy_success_{scenario['id'].replace('-', '_')}_{side}"
        module = _load_module(module_path, identifier)
        _MODULES[key] = module
    _set_target_globals(module, binary, program)
    test_class = getattr(module, scenario["test_class"])
    if scenario["id"] == "05-theme-set-browser":
        test_class.binary = binary
    if scenario["id"] == "10-theme-set-vscode":
        test_class.binary = binary
        module.EVIDENCE = evidence / "10"
    if key not in _SETUP_CLASSES:
        if hasattr(test_class, "setUpClass"):
            test_class.setUpClass()
        _SETUP_CLASSES.add(key)
    return module, test_class


def _run_scenario_body(scenario_id: str, module: Any, test_class: Any) -> None:
    instance = test_class("runTest")
    needs_setup = scenario_id in {
        "01-notification-time", "04-power-present", "06-default-browser",
        "07-workspace-layout-toggle", "09-audio-output-volume",
    }
    setup_started = False
    try:
        if needs_setup:
            setup_started = True
            instance.setUp()
        if scenario_id == "01-notification-time":
            instance.compare(notification_stdout="recorded\n")
        elif scenario_id == "02-theme-current":
            instance.run_case(test_class.cases[0])
        elif scenario_id == "03-update-analyze-logs":
            instance.differential("success.log", [module.UPDATE, module.SUCCESS])
        elif scenario_id == "04-power-present":
            instance.supply()
            instance.compare(0)
        elif scenario_id == "05-theme-set-browser":
            pair = instance.invoke_pair("250,249,246\n", {"policy_stdout": "policy written\n"})
            instance.assert_parity(pair, "faf9f6")
        elif scenario_id == "06-default-browser":
            instance.compare(args=("firefox",))
        elif scenario_id == "07-workspace-layout-toggle":
            instance.compare()
        elif scenario_id == "08-webapp-remove":
            instance.case(
                arguments=("Space", "App"),
                expected_name="Space App",
                expected_removed=instance.removals(
                    "Space App", "space-app", "nested/Space App.desktop"
                ),
                expected_launcher="nested/Space App.desktop",
            )
        elif scenario_id == "09-audio-output-volume":
            instance.compare()
        elif scenario_id == "10-theme-set-vscode":
            pair = instance.pair("absent")
            instance.assert_pair(pair)
        else:
            raise ValueError(f"unknown benchmark scenario {scenario_id}")
    finally:
        if setup_started:
            tear_down = getattr(instance, "tearDown", None)
            if tear_down:
                tear_down()
            instance.doCleanups()


def run_fixture_once(scenario: dict[str, str], side: str, binary: Path, program: Path) -> dict[str, Any]:
    if side not in ("baseline", "candidate"):
        raise ValueError(f"invalid benchmark side: {side}")
    binary = _verify_executable(binary, side + " Execute binary")
    program = program.resolve(strict=True)
    previous_environment = {
        name: os.environ.get(name)
        for name in ("EXECUTE_TEST_BINARY", "OMARCHY_REWRITE_EVIDENCE_DIR", "PYTHONDONTWRITEBYTECODE")
    }
    with tempfile.TemporaryDirectory(prefix="omarchy-success-evidence-") as evidence_dir:
        evidence = Path(evidence_dir)
        os.environ["EXECUTE_TEST_BINARY"] = str(binary)
        os.environ["OMARCHY_REWRITE_EVIDENCE_DIR"] = str(evidence)
        os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
        try:
            module, test_class = _prepare_fixture(scenario, side, binary, program, evidence)
            original_module_root = getattr(module, "ROOT", None)
            legacy_catalog_sha256: str | None = None
            if side == "baseline" and scenario["id"] in {
                "05-theme-set-browser", "10-theme-set-vscode"
            }:
                legacy_root = evidence / "legacy-baseline"
                _, legacy_catalog_sha256 = make_legacy_catalog(legacy_root)
                module.ROOT = legacy_root
            original_run = subprocess.run
            captures: list[dict[str, Any]] = []

            def measured_run(command: Any, *args: Any, **kwargs: Any) -> Any:
                if isinstance(command, (list, tuple)) and len(command) >= 2:
                    try:
                        invoked_binary = Path(os.fspath(command[0])).resolve()
                        invoked_program = Path(os.fspath(command[1])).resolve()
                    except (TypeError, OSError):
                        invoked_binary = None
                        invoked_program = None
                    if invoked_binary == binary and invoked_program == program:
                        start = time.perf_counter_ns()
                        completed = original_run(command, *args, **kwargs)
                        elapsed = time.perf_counter_ns() - start
                        captures.append(
                            {
                                "elapsed_ns": elapsed,
                                "status": completed.returncode,
                                "stdout": completed.stdout if isinstance(completed.stdout, bytes) else str(completed.stdout).encode(),
                                "stderr": completed.stderr if isinstance(completed.stderr, bytes) else str(completed.stderr).encode(),
                            }
                        )
                        return completed
                return original_run(command, *args, **kwargs)

            try:
                subprocess.run = measured_run  # type: ignore[assignment]
                _run_scenario_body(scenario["id"], module, test_class)
            finally:
                subprocess.run = original_run  # type: ignore[assignment]
                if original_module_root is not None:
                    module.ROOT = original_module_root
            if len(captures) != 1:
                raise AssertionError(
                    f"{scenario['id']} {side} fixture executed {len(captures)} measured calls; expected exactly one"
                )
            capture = captures[0]
            return {
                "elapsed_ns": capture["elapsed_ns"],
                "status": capture["status"],
                "stdout_b64": base64.b64encode(capture["stdout"]).decode("ascii"),
                "stderr_b64": base64.b64encode(capture["stderr"]).decode("ascii"),
                "stdout_sha256": hashlib.sha256(capture["stdout"]).hexdigest(),
                "stderr_sha256": hashlib.sha256(capture["stderr"]).hexdigest(),
                "baseline_compatibility_manifest_sha256": legacy_catalog_sha256,
                "differential_assertions": "passed",
            }
        finally:
            for name, value in previous_environment.items():
                if value is None:
                    os.environ.pop(name, None)
                else:
                    os.environ[name] = value


def assert_success_parity(baseline: dict[str, Any], candidate: dict[str, Any], scenario_id: str) -> None:
    for side, observation in (("baseline", baseline), ("candidate", candidate)):
        if observation["status"] != 0:
            raise AssertionError(f"{scenario_id} {side} did not exit successfully: {observation['status']}")
    for key in ("status", "stdout_b64", "stderr_b64"):
        if baseline[key] != candidate[key]:
            raise AssertionError(f"{scenario_id} baseline and candidate differ in {key}")


def _environment() -> dict[str, Any]:
    return {
        "os": platform.system(),
        "os_release": platform.release(),
        "platform": platform.platform(),
        "architecture": platform.machine(),
        "processor": platform.processor() or None,
        "logical_cpu_count": os.cpu_count(),
        "python": sys.version.splitlines()[0],
        "bash": shutil.which("bash"),
        "locale": {name: os.environ.get(name) for name in ("LANG", "LC_ALL", "TZ")},
        "path_sha256": hashlib.sha256(os.environ.get("PATH", "").encode()).hexdigest(),
    }


def run_benchmark(args: argparse.Namespace) -> dict[str, Any]:
    if not args.final_release_build_confirmed:
        raise ValueError("pass --final-release-build-confirmed only after the final release build is ready")
    if not args.measurement_window_idle:
        raise ValueError("pass --measurement-window-idle only after builds and tests have stopped")
    if args.samples <= 0 or args.warmups <= 0:
        raise ValueError("samples and warmups must both be positive")
    report_path = validate_report_path(args.report)
    baseline = verify_baseline(args.baseline_dir)
    baseline_binary = Path(baseline["execute"]["path"])
    candidate_binary = _verify_executable(args.candidate_binary, "final candidate Execute binary")
    baseline_root = Path(baseline["directory"])
    candidate_programs = _current_programs()
    baseline_programs = {path.name: path for path in baseline_root.glob("*.program")}
    if set(candidate_programs) != set(baseline_programs):
        raise ValueError("baseline and candidate program inventories do not match")

    initial_hashes = {
        "baseline_execute": sha256_file(baseline_binary),
        "candidate_execute": sha256_file(candidate_binary),
        "sources": source_hashes(baseline_root),
    }
    source_digest = combined_source_hash(initial_hashes["sources"])
    correct_outputs: dict[str, Any] = {}
    for scenario in SCENARIOS:
        old = run_fixture_once(scenario, "baseline", baseline_binary, baseline_programs[scenario["id"] + ".program"])
        new = run_fixture_once(scenario, "candidate", candidate_binary, candidate_programs[scenario["id"] + ".program"])
        assert_success_parity(old, new, scenario["id"])
        correct_outputs[scenario["id"]] = {
            "baseline": {key: old[key] for key in ("status", "stdout_b64", "stderr_b64", "stdout_sha256", "stderr_sha256")},
            "candidate": {key: new[key] for key in ("status", "stdout_b64", "stderr_b64", "stdout_sha256", "stderr_sha256")},
            "bash_oracle_and_effect_assertions": "passed independently for both sides",
            "baseline_compatibility_manifest_sha256": old["baseline_compatibility_manifest_sha256"],
        }

    measurements: dict[str, Any] = {}
    for scenario_index, scenario in enumerate(SCENARIOS):
        program_paths = {
            "baseline": baseline_programs[scenario["id"] + ".program"],
            "candidate": candidate_programs[scenario["id"] + ".program"],
        }
        executables = {"baseline": baseline_binary, "candidate": candidate_binary}
        side_samples: dict[str, list[int]] = {"baseline": [], "candidate": []}
        raw_order: list[dict[str, Any]] = []
        # Every warmup and measured round includes both sides, with the first
        # side alternating; the fixture runs its Bash oracle before the timed
        # Execute call and performs correctness/effects checks on every sample.
        for warmup_index in range(args.warmups):
            order = interleaved_order(warmup_index + scenario_index)
            paired: dict[str, dict[str, Any]] = {}
            for side in order:
                paired[side] = run_fixture_once(scenario, side, executables[side], program_paths[side])
            assert_success_parity(paired["baseline"], paired["candidate"], scenario["id"])
        for sample_index in range(args.samples):
            order = interleaved_order(sample_index + args.warmups + scenario_index)
            paired = {}
            for side in order:
                paired[side] = run_fixture_once(scenario, side, executables[side], program_paths[side])
                side_samples[side].append(paired[side]["elapsed_ns"])
                raw_order.append(
                    {
                        "sample_index": sample_index,
                        "side": side,
                        "elapsed_ns": paired[side]["elapsed_ns"],
                        "status": paired[side]["status"],
                        "stdout_sha256": paired[side]["stdout_sha256"],
                        "stderr_sha256": paired[side]["stderr_sha256"],
                    }
                )
            assert_success_parity(paired["baseline"], paired["candidate"], scenario["id"])
        measurements[scenario["id"]] = {
            "fixture": scenario["fixture"],
            "oracle_assertions": scenario["assertions"],
            "timed_boundary": "one Execute subprocess only; fixture setup and Bash oracle are excluded",
            "warmups_per_side": args.warmups,
            "samples_per_side": args.samples,
            "summary_ns": {side: summarize(values) for side, values in side_samples.items()},
            "raw_interleaved_samples": raw_order,
            "correctness": correct_outputs[scenario["id"]],
        }

    final_hashes = {
        "baseline_execute": sha256_file(baseline_binary),
        "candidate_execute": sha256_file(candidate_binary),
        "sources": source_hashes(baseline_root),
    }
    if final_hashes != initial_hashes:
        raise RuntimeError("baseline, candidate or source files changed during measurement; no report was written")
    return {
        "schema": "execute.omarchy-success-pairs/1",
        "measured_at_utc": datetime.now(timezone.utc).isoformat(),
        "measurement_policy": {
            "final_release_build_confirmed": True,
            "measurement_window_idle_confirmed": True,
            "cargo_invoked": False,
            "correctness_and_effect_assertions_precede_timing": True,
            "fixture_oracle": "Each selected existing differential fixture independently compares its implementation with pinned Bash and asserts output/status plus recorded effects.",
            "pairing": "Baseline and candidate are both sampled in each round; first side alternates by round and workload.",
            "timed_boundary": "Only the selected Execute subprocess wall time; fixture construction, Bash oracle and effect assertions are excluded.",
            "statistics": "median and nearest-rank p95; every measured nanosecond sample retained",
            "claim_boundary": "Only these ten successful owned fixtures; intentional behavior changes and correctness improvements are excluded, and no universal speed claim follows.",
            "legacy_baseline_catalog": "For the two fixture adapters that always pass --manifest-dir, the old direct-call program receives one inert legacy-shaped manifest; the candidate receives the current manifest directory.",
        },
        "source": {
            "git_revision": _git_revision(),
            "working_tree_status": "dirty" if _git_status() else "clean",
            "combined_source_sha256": source_digest,
            "files_sha256": initial_hashes["sources"],
        },
        "baseline": baseline,
        "baseline_compatibility_manifest_sha256": legacy_catalog_sha256(),
        "candidate": {
            "execute": {"path": str(candidate_binary), "sha256": initial_hashes["candidate_execute"]},
            "programs": {
                path.name: {"path": str(path), "sha256": sha256_file(path)}
                for path in sorted(candidate_programs.values())
            },
        },
        "environment": _environment(),
        "sample_counts": {"warmups_per_side_per_scenario": args.warmups, "measured_per_side_per_scenario": args.samples},
        "scenarios": measurements,
    }


def _git_revision() -> str | None:
    git = shutil.which("git")
    if not git:
        return None
    result = subprocess.run([git, "-C", str(ROOT), "rev-parse", "HEAD"], capture_output=True, text=True, check=False)
    return result.stdout.strip() if result.returncode == 0 else None


def _git_status() -> str | None:
    git = shutil.which("git")
    if not git:
        return None
    result = subprocess.run([git, "-C", str(ROOT), "status", "--porcelain"], capture_output=True, text=True, check=False)
    return result.stdout.strip() if result.returncode == 0 else None


DESKTOP_LATENCY_SCHEMA = "execute.omarchy-desktop-latency/1"
DEFAULT_DRY_RUN_SEED = 0x0438

PERCEPTUAL_BUDGETS_MS: dict[str, float] = {
    "single_frame_ideal": 16.0,
    "imperceptible": 50.0,
    "interactive_ceiling": 100.0,
}

KEYBINDING_SCENARIOS: list[dict[str, Any]] = [
    {
        "id": "kb-01-launch-or-focus",
        "category": "launcher",
        "description": "omarchy-launch-or-focus client lookup and compositor dispatch",
        "default_budget_tier": "single_frame_ideal",
        "default_cold_budget_tier": "imperceptible",
        "linked_fixture": None,
        "mock_cold_ms": 22.0,
        "mock_warm_ms": 6.5,
        "mock_bash_ms": 68.0,
    },
    {
        "id": "kb-02-workspace-layout-toggle",
        "category": "toggle",
        "description": "Toggle workspace layout between dwindle and scrolling",
        "default_budget_tier": "single_frame_ideal",
        "default_cold_budget_tier": "imperceptible",
        "linked_fixture": "07-workspace-layout-toggle",
        "mock_cold_ms": 18.0,
        "mock_warm_ms": 4.2,
        "mock_bash_ms": 34.0,
    },
    {
        "id": "kb-03-audio-volume-step",
        "category": "toggle",
        "description": "Raise output audio volume step and trigger OSD feedback",
        "default_budget_tier": "single_frame_ideal",
        "default_cold_budget_tier": "imperceptible",
        "linked_fixture": "09-audio-output-volume",
        "mock_cold_ms": 19.5,
        "mock_warm_ms": 5.0,
        "mock_bash_ms": 42.0,
    },
    {
        "id": "kb-04-notification-time",
        "category": "notification",
        "description": "Display current date/time desktop notification",
        "default_budget_tier": "imperceptible",
        "default_cold_budget_tier": "imperceptible",
        "linked_fixture": "01-notification-time",
        "mock_cold_ms": 17.5,
        "mock_warm_ms": 6.0,
        "mock_bash_ms": 29.0,
    },
    {
        "id": "kb-05-theme-current",
        "category": "theme_switch",
        "description": "Query active Omarchy theme name",
        "default_budget_tier": "imperceptible",
        "default_cold_budget_tier": "imperceptible",
        "linked_fixture": "02-theme-current",
        "mock_cold_ms": 15.0,
        "mock_warm_ms": 4.8,
        "mock_bash_ms": 26.0,
    },
    {
        "id": "kb-06-theme-set-browser",
        "category": "theme_switch",
        "description": "Apply theme color policy to browser configuration",
        "default_budget_tier": "interactive_ceiling",
        "default_cold_budget_tier": "interactive_ceiling",
        "linked_fixture": "05-theme-set-browser",
        "mock_cold_ms": 46.0,
        "mock_warm_ms": 18.0,
        "mock_bash_ms": 94.0,
    },
    {
        "id": "kb-07-theme-set-vscode",
        "category": "theme_switch",
        "description": "Apply theme update across installed code editors",
        "default_budget_tier": "interactive_ceiling",
        "default_cold_budget_tier": "interactive_ceiling",
        "linked_fixture": "10-theme-set-vscode",
        "mock_cold_ms": 52.0,
        "mock_warm_ms": 21.0,
        "mock_bash_ms": 112.0,
    },
    {
        "id": "kb-08-launcher-menu",
        "category": "launcher",
        "description": "Application launcher / menu open and selection dispatch",
        "default_budget_tier": "imperceptible",
        "default_cold_budget_tier": "interactive_ceiling",
        "linked_fixture": "08-webapp-remove",
        "mock_cold_ms": 34.0,
        "mock_warm_ms": 11.5,
        "mock_bash_ms": 74.0,
    },
    {
        "id": "kb-09-default-browser-toggle",
        "category": "toggle",
        "description": "Query or toggle default browser XDG handler with notification",
        "default_budget_tier": "imperceptible",
        "default_cold_budget_tier": "imperceptible",
        "linked_fixture": "06-default-browser",
        "mock_cold_ms": 26.0,
        "mock_warm_ms": 9.0,
        "mock_bash_ms": 58.0,
    },
    {
        "id": "kb-10-power-present-notify",
        "category": "notification",
        "description": "Check AC power supply presence and surface notification",
        "default_budget_tier": "imperceptible",
        "default_cold_budget_tier": "imperceptible",
        "linked_fixture": "04-power-present",
        "mock_cold_ms": 16.5,
        "mock_warm_ms": 4.5,
        "mock_bash_ms": 24.0,
    },
]

HARDWARE_ONLY_SCENARIOS: list[dict[str, Any]] = [
    {
        "id": "hw-01-monitor-hotplug",
        "category": "hotplug",
        "description": "Monitor hot-plug event to applied Hyprland layout (issue #335)",
        "metrics": ["event_to_layout_ms"],
        "budget_ms": PERCEPTUAL_BUDGETS_MS["interactive_ceiling"],
        "requires": ["real_omarchy_session", "physical_display_hotplug"],
    },
    {
        "id": "hw-02-idle-listener-10m",
        "category": "idle_cost",
        "description": "Resident listener idle CPU% and RSS over 10 minutes vs Bash+socat",
        "duration_seconds": 600,
        "metrics": ["idle_cpu_pct", "idle_rss_kb"],
        "requires": ["real_omarchy_session", "dedicated_hardware_window"],
    },
]

_VALID_BUDGET_METRICS = {
    "p50_ms": "p50_ms",
    "p95_ms": "p95_ms",
    "p99_ms": "p99_ms",
    "max_ms": "max_ms",
}


def classify_perceptual_tier(latency_ms: float) -> str:
    """Classify a latency measurement against perceptual responsiveness thresholds."""
    if latency_ms < PERCEPTUAL_BUDGETS_MS["single_frame_ideal"]:
        return "single_frame_ideal"
    if latency_ms < PERCEPTUAL_BUDGETS_MS["imperceptible"]:
        return "imperceptible"
    if latency_ms < PERCEPTUAL_BUDGETS_MS["interactive_ceiling"]:
        return "interactive_ceiling"
    return "over_ceiling"


def _validate_positive_ms(value: float, label: str) -> float:
    numeric = float(value)
    if not math.isfinite(numeric) or numeric <= 0.0:
        raise ValueError(f"{label} must be a positive finite number of milliseconds")
    return numeric


def resolve_scenario_budgets(
    tier: str = "imperceptible",
    *,
    p50_ms: float | None = None,
    p95_ms: float | None = None,
    p99_ms: float | None = None,
    max_ms: float | None = None,
) -> dict[str, float]:
    """Build strict upper-bound latency budgets (< limit_ms) for a scenario arm."""
    if tier not in PERCEPTUAL_BUDGETS_MS:
        raise ValueError(
            f"unknown budget tier {tier!r}; expected one of {sorted(PERCEPTUAL_BUDGETS_MS)}"
        )
    explicit: dict[str, float] = {}
    for metric, raw in (
        ("p50_ms", p50_ms),
        ("p95_ms", p95_ms),
        ("p99_ms", p99_ms),
        ("max_ms", max_ms),
    ):
        if raw is not None:
            explicit[metric] = _validate_positive_ms(raw, f"budget {metric}")
    if explicit:
        return explicit
    return {"p95_ms": PERCEPTUAL_BUDGETS_MS[tier]}


def evaluate_latency_budget(summary: dict[str, Any], budgets: dict[str, float]) -> dict[str, Any]:
    """Evaluate a latency summary strictly (< limit_ms) against configured budgets."""
    if not budgets:
        raise ValueError("budget evaluation requires at least one metric limit")
    checks: dict[str, dict[str, Any]] = {}
    failures: list[str] = []
    for metric, limit_raw in sorted(budgets.items()):
        if metric not in _VALID_BUDGET_METRICS:
            raise ValueError(f"unsupported budget metric: {metric!r}")
        limit_ms = _validate_positive_ms(limit_raw, f"budget {metric}")
        actual_raw = summary.get(metric)
        if actual_raw is None:
            raise ValueError(f"latency summary is missing required metric: {metric!r}")
        actual_ms = float(actual_raw)
        passed = actual_ms < limit_ms
        checks[metric] = {
            "actual_ms": actual_ms,
            "limit_ms": limit_ms,
            "passed": passed,
            "margin_ms": limit_ms - actual_ms,
        }
        if not passed:
            failures.append(f"{metric}={actual_ms:.3f}ms >= budget {limit_ms:.3f}ms")
    reference_ms = float(summary.get("p95_ms", summary.get("p50_ms", 0.0)))
    return {
        "tier": classify_perceptual_tier(reference_ms),
        "checks": checks,
        "passed": len(failures) == 0,
        "failures": failures,
    }


def make_mock_command_runner(
    seed: int = DEFAULT_DRY_RUN_SEED,
    overrides: dict[str, dict[str, float]] | None = None,
) -> Callable[[dict[str, Any], str, int, bool], float]:
    """Create a deterministic mock runner returning synthetic elapsed milliseconds."""
    rng = random.Random(seed)

    def _run(scenario: dict[str, Any], arm: str, round_index: int, is_warmup: bool) -> float:
        del round_index
        scenario_overrides = (overrides or {}).get(scenario["id"], {})
        if arm in scenario_overrides:
            base = float(scenario_overrides[arm])
        else:
            base = float(scenario[f"mock_{arm}_ms"])
        # Warmup rounds are slightly slower to emulate first-touch cache settling.
        warmup_factor = 1.08 if is_warmup else 1.0
        jitter = rng.uniform(-0.08, 0.08)
        return max(0.05, round(base * warmup_factor * (1.0 + jitter), 4))

    return _run


def run_subprocess_timed(
    command: list[str],
    *,
    cwd: Path | None = None,
    timeout: float = 30.0,
) -> float:
    """Execute one command subprocess and return elapsed wall-clock milliseconds."""
    if not command:
        raise ValueError("command must be a non-empty argument list")
    started = time.perf_counter_ns()
    completed = subprocess.run(
        command,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        cwd=cwd,
        timeout=timeout,
        check=False,
    )
    elapsed_ms = (time.perf_counter_ns() - started) / 1_000_000.0
    if completed.returncode != 0:
        stderr = completed.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(
            f"command failed with status {completed.returncode}: {command!r}: {stderr}"
        )
    return elapsed_ms


def _interleaved_arms(arms: tuple[str, ...], round_index: int) -> tuple[str, ...]:
    shift = round_index % len(arms)
    return arms[shift:] + arms[:shift]


def measure_keybinding_scenario(
    scenario: dict[str, Any],
    *,
    samples: int,
    warmups: int,
    runner: Callable[[dict[str, Any], str, int, bool], float],
    include_bash: bool = False,
    warm_budgets: dict[str, float] | None = None,
    cold_budgets: dict[str, float] | None = None,
) -> dict[str, Any]:
    """Measure paired cold/warm (and optional Bash) latencies for one keybinding scenario."""
    if samples <= 0:
        raise ValueError("samples must be positive")
    if warmups < 0:
        raise ValueError("warmups must not be negative")

    bash_compare = load_bash_compare()
    arms: tuple[str, ...] = ("cold", "warm", "bash") if include_bash else ("cold", "warm")

    for warmup_index in range(warmups):
        for arm in _interleaved_arms(arms, warmup_index):
            runner(scenario, arm, warmup_index, True)

    samples_by_arm: dict[str, list[float]] = {arm: [] for arm in arms}
    raw_interleaved: list[dict[str, Any]] = []
    for sample_index in range(samples):
        for arm in _interleaved_arms(arms, sample_index + warmups):
            elapsed_ms = float(runner(scenario, arm, sample_index, False))
            if not math.isfinite(elapsed_ms) or elapsed_ms < 0.0:
                raise ValueError(
                    f"invalid elapsed_ms {elapsed_ms!r} for {scenario['id']} arm={arm}"
                )
            samples_by_arm[arm].append(elapsed_ms)
            raw_interleaved.append(
                {
                    "sample_index": sample_index,
                    "arm": arm,
                    "elapsed_ms": elapsed_ms,
                }
            )

    summaries: dict[str, dict[str, Any]] = {
        arm: bash_compare.latency_summary(values)
        for arm, values in samples_by_arm.items()
    }
    paired: dict[str, dict[str, Any]] = {
        "warm_vs_cold": bash_compare.paired_comparison_summary(
            samples_by_arm["cold"], samples_by_arm["warm"]
        )
    }
    if include_bash:
        paired["warm_vs_bash"] = bash_compare.paired_comparison_summary(
            samples_by_arm["bash"], samples_by_arm["warm"]
        )
        paired["cold_vs_bash"] = bash_compare.paired_comparison_summary(
            samples_by_arm["bash"], samples_by_arm["cold"]
        )

    effective_warm_budgets = warm_budgets or resolve_scenario_budgets(
        scenario["default_budget_tier"]
    )
    effective_cold_budgets = cold_budgets or resolve_scenario_budgets(
        scenario["default_cold_budget_tier"]
    )
    budget_results = {
        "warm": evaluate_latency_budget(summaries["warm"], effective_warm_budgets),
        "cold": evaluate_latency_budget(summaries["cold"], effective_cold_budgets),
    }

    return {
        "id": scenario["id"],
        "category": scenario["category"],
        "description": scenario["description"],
        "linked_fixture": scenario.get("linked_fixture"),
        "status": "measured",
        "warmups_per_arm": warmups,
        "samples_per_arm": samples,
        "arms": {
            arm: {
                "summary_ms": summaries[arm],
                "samples_ms": samples_by_arm[arm],
            }
            for arm in arms
        },
        "paired": paired,
        "budgets": {
            "warm": effective_warm_budgets,
            "cold": effective_cold_budgets,
        },
        "budget_evaluation": budget_results,
        "raw_interleaved_samples": raw_interleaved,
    }


def _select_keybinding_scenarios(scenario_ids: list[str] | None) -> list[dict[str, Any]]:
    if not scenario_ids:
        return list(KEYBINDING_SCENARIOS)
    by_id = {entry["id"]: entry for entry in KEYBINDING_SCENARIOS}
    selected: list[dict[str, Any]] = []
    for scenario_id in scenario_ids:
        if scenario_id not in by_id:
            raise ValueError(f"unknown keybinding scenario: {scenario_id!r}")
        if by_id[scenario_id] not in selected:
            selected.append(by_id[scenario_id])
    return selected


def _pending_hardware_entry(entry: dict[str, Any], reason: str) -> dict[str, Any]:
    return {
        "id": entry["id"],
        "category": entry["category"],
        "description": entry["description"],
        "status": "pending_hardware",
        "measured": False,
        "pending_reason": reason,
        "requires": list(entry.get("requires", ["real_omarchy_session"])),
        "metrics": list(entry.get("metrics", [])),
        **({"duration_seconds": entry["duration_seconds"]} if "duration_seconds" in entry else {}),
        **({"budget_ms": entry["budget_ms"]} if "budget_ms" in entry else {}),
    }


def run_desktop_latency_benchmark(
    *,
    samples: int = DEFAULT_SAMPLES,
    warmups: int = DEFAULT_WARMUPS,
    dry_run: bool = False,
    runner: Callable[[dict[str, Any], str, int, bool], float] | None = None,
    command_map: dict[str, dict[str, list[str]]] | None = None,
    scenario_ids: list[str] | None = None,
    include_bash: bool = False,
    budget_tier: str | None = None,
    budget_p50_ms: float | None = None,
    budget_p95_ms: float | None = None,
    budget_p99_ms: float | None = None,
    budget_max_ms: float | None = None,
    seed: int = DEFAULT_DRY_RUN_SEED,
    check_arm: str = "warm",
) -> dict[str, Any]:
    """Run the desktop-perceived keybinding-to-action latency suite (issue #438)."""
    if samples <= 0:
        raise ValueError("samples must be positive")
    if warmups < 0:
        raise ValueError("warmups must not be negative")
    if check_arm not in ("warm", "cold", "both"):
        raise ValueError(f"invalid check_arm: {check_arm!r}")

    bash_compare = load_bash_compare()
    host = bash_compare.hardware_metadata()
    real_omarchy = bool(host["desktop_session"]["real_omarchy_session"])
    selected = _select_keybinding_scenarios(scenario_ids)

    if dry_run:
        measurement_mode = "dry_run"
        active_runner: Callable[[dict[str, Any], str, int, bool], float] | None = (
            make_mock_command_runner(seed=seed)
        )
    elif runner is not None:
        measurement_mode = "mock"
        active_runner = runner
    else:
        measurement_mode = "live"
        active_runner = None

    has_explicit_budget = any(
        value is not None for value in (budget_p50_ms, budget_p95_ms, budget_p99_ms, budget_max_ms)
    )
    hardware_pending_reasons: list[str] = []
    if measurement_mode == "dry_run":
        hardware_pending_reasons.append("dry_run_synthetic_runner")
    elif measurement_mode == "mock":
        hardware_pending_reasons.append("custom_mock_runner")
    if not real_omarchy:
        hardware_pending_reasons.append("no_real_omarchy_hyprland_session")

    scenarios_out: dict[str, dict[str, Any]] = {}
    for scenario in selected:
        scenario_tier = budget_tier or scenario["default_budget_tier"]
        cold_tier = budget_tier or scenario["default_cold_budget_tier"]
        warm_budget = resolve_scenario_budgets(
            scenario_tier,
            p50_ms=budget_p50_ms,
            p95_ms=budget_p95_ms,
            p99_ms=budget_p99_ms,
            max_ms=budget_max_ms,
        )
        cold_budget = (
            resolve_scenario_budgets(
                cold_tier,
                p50_ms=budget_p50_ms,
                p95_ms=budget_p95_ms,
                p99_ms=budget_p99_ms,
                max_ms=budget_max_ms,
            )
            if has_explicit_budget or budget_tier is not None
            else resolve_scenario_budgets(cold_tier)
        )

        if active_runner is not None:
            scenarios_out[scenario["id"]] = measure_keybinding_scenario(
                scenario,
                samples=samples,
                warmups=warmups,
                runner=active_runner,
                include_bash=include_bash,
                warm_budgets=warm_budget,
                cold_budgets=cold_budget,
            )
        else:
            commands = (command_map or {}).get(scenario["id"])
            if not commands or "cold" not in commands or "warm" not in commands:
                scenarios_out[scenario["id"]] = _pending_hardware_entry(
                    {
                        **scenario,
                        "metrics": ["p50_ms", "p95_ms", "p99_ms", "max_ms"],
                        "requires": ["command_map_entry", "real_omarchy_session"],
                    },
                    "missing_live_command_mapping",
                )
                continue

            def _live_runner(
                sc: dict[str, Any], arm: str, round_index: int, is_warmup: bool
            ) -> float:
                del round_index, is_warmup
                return run_subprocess_timed((command_map or {})[sc["id"]][arm])

            scenarios_out[scenario["id"]] = measure_keybinding_scenario(
                scenario,
                samples=samples,
                warmups=warmups,
                runner=_live_runner,
                include_bash=include_bash and "bash" in commands,
                warm_budgets=warm_budget,
                cold_budgets=cold_budget,
            )

    hw_reason = (
        hardware_pending_reasons[0]
        if hardware_pending_reasons
        else "external_physical_hardware_suite"
    )
    hardware_only_out = {
        entry["id"]: _pending_hardware_entry(entry, hw_reason)
        for entry in HARDWARE_ONLY_SCENARIOS
    }

    pending_ids = [
        sc_id for sc_id, entry in scenarios_out.items() if entry.get("status") == "pending_hardware"
    ] + [
        hw_id for hw_id, entry in hardware_only_out.items() if entry.get("status") == "pending_hardware"
    ]

    report: dict[str, Any] = {
        "schema": DESKTOP_LATENCY_SCHEMA,
        "measured_at_utc": datetime.now(timezone.utc).isoformat(),
        "measurement_mode": measurement_mode,
        "hardware_validated": measurement_mode == "live" and real_omarchy and not pending_ids,
        "hardware_pending_reasons": hardware_pending_reasons,
        "dry_run_seed": seed if measurement_mode == "dry_run" else None,
        "perceptual_budgets_ms": dict(PERCEPTUAL_BUDGETS_MS),
        "sample_counts": {"warmups_per_arm": warmups, "samples_per_arm": samples},
        "source": {
            "git_revision": _git_revision(),
            "working_tree_status": "dirty" if _git_status() else "clean",
        },
        "environment": host,
        "scenarios": scenarios_out,
        "hardware_only_scenarios": hardware_only_out,
        "pending_hardware_scenarios": pending_ids,
    }
    report["budget_summary"] = check_report_budgets(report, arm=check_arm)
    return report


def check_report_budgets(
    report: dict[str, Any],
    *,
    arm: str = "warm",
    budget_tier: str | None = None,
    p50_ms: float | None = None,
    p95_ms: float | None = None,
    p99_ms: float | None = None,
    max_ms: float | None = None,
    fail_on_pending: bool = False,
) -> dict[str, Any]:
    """Validate a desktop-latency report against embedded or overridden perceptual budgets."""
    if not isinstance(report, dict):
        raise ValueError("report must be a JSON object")
    if report.get("schema") != DESKTOP_LATENCY_SCHEMA:
        raise ValueError(
            f"unsupported report schema {report.get('schema')!r}; expected {DESKTOP_LATENCY_SCHEMA!r}"
        )
    scenarios = report.get("scenarios")
    if not isinstance(scenarios, dict) or not scenarios:
        raise ValueError("report must contain a non-empty 'scenarios' object")
    if arm not in ("warm", "cold", "both"):
        raise ValueError(f"invalid arm {arm!r}; expected 'warm', 'cold', or 'both'")

    has_override = budget_tier is not None or any(
        value is not None for value in (p50_ms, p95_ms, p99_ms, max_ms)
    )
    override_budgets = (
        resolve_scenario_budgets(
            budget_tier or "imperceptible",
            p50_ms=p50_ms,
            p95_ms=p95_ms,
            p99_ms=p99_ms,
            max_ms=max_ms,
        )
        if has_override
        else None
    )

    arms_to_check = ("warm", "cold") if arm == "both" else (arm,)
    passed_scenarios: list[str] = []
    failed_scenarios: dict[str, dict[str, Any]] = {}
    pending_scenarios: list[str] = []
    results_by_scenario: dict[str, dict[str, Any]] = {}

    for scenario_id, entry in scenarios.items():
        if not isinstance(entry, dict):
            raise ValueError(f"scenario entry {scenario_id!r} must be an object")
        if entry.get("status") == "pending_hardware":
            pending_scenarios.append(scenario_id)
            results_by_scenario[scenario_id] = {"status": "pending_hardware", "arms": {}}
            continue
        arm_entries = entry.get("arms")
        if not isinstance(arm_entries, dict):
            raise ValueError(f"scenario {scenario_id!r} is missing 'arms'")
        embedded_budgets = entry.get("budgets") if isinstance(entry.get("budgets"), dict) else {}
        arm_results: dict[str, dict[str, Any]] = {}
        scenario_failed = False
        for target_arm in arms_to_check:
            arm_data = arm_entries.get(target_arm)
            if not isinstance(arm_data, dict) or not isinstance(arm_data.get("summary_ms"), dict):
                raise ValueError(f"scenario {scenario_id!r} is missing summary_ms for arm {target_arm!r}")
            budgets = (
                override_budgets
                if override_budgets is not None
                else embedded_budgets.get(target_arm)
            )
            if not isinstance(budgets, dict) or not budgets:
                budgets = resolve_scenario_budgets("imperceptible")
            evaluation = evaluate_latency_budget(arm_data["summary_ms"], budgets)
            arm_results[target_arm] = evaluation
            if not evaluation["passed"]:
                scenario_failed = True
        results_by_scenario[scenario_id] = {
            "status": "fail" if scenario_failed else "pass",
            "arms": arm_results,
        }
        if scenario_failed:
            failed_scenarios[scenario_id] = arm_results
        else:
            passed_scenarios.append(scenario_id)

    hw_only = report.get("hardware_only_scenarios", {})
    if isinstance(hw_only, dict):
        for hw_id, hw_entry in hw_only.items():
            if isinstance(hw_entry, dict) and hw_entry.get("status") == "pending_hardware":
                if hw_id not in pending_scenarios:
                    pending_scenarios.append(hw_id)

    passed = len(failed_scenarios) == 0 and (not fail_on_pending or len(pending_scenarios) == 0)
    return {
        "checked_arm": arm,
        "override_applied": has_override,
        "passed": passed,
        "fail_on_pending": fail_on_pending,
        "passed_scenarios": passed_scenarios,
        "failed_scenarios": failed_scenarios,
        "pending_hardware_scenarios": pending_scenarios,
        "results": results_by_scenario,
    }


def format_desktop_latency_summary(report: dict[str, Any], check_result: dict[str, Any]) -> str:
    """Format a concise human-readable desktop latency summary table."""
    lines = [
        f"Desktop latency report ({report.get('schema')}) "
        f"mode={report.get('measurement_mode')} "
        f"hardware_validated={report.get('hardware_validated')}",
        "| scenario | category | cold p50 | warm p50 | warm p95 | warm p99 | warm max | delta | wilcoxon | budget |",
        "|---|---|---:|---:|---:|---:|---:|---:|---|---|",
    ]
    for scenario_id, entry in report.get("scenarios", {}).items():
        if entry.get("status") == "pending_hardware":
            lines.append(
                f"| {scenario_id} | {entry.get('category', '-')} | - | - | - | - | - | - | - | pending_hardware |"
            )
            continue
        cold = entry["arms"]["cold"]["summary_ms"]
        warm = entry["arms"]["warm"]["summary_ms"]
        paired = entry["paired"]["warm_vs_cold"]
        delta_pct = paired["median_delta_pct"]
        delta_text = f"{delta_pct:+.1f}%" if delta_pct is not None else "-"
        wilc = paired["wilcoxon"]
        p_val = wilc["p_value_approx"]
        wilc_text = f"{wilc['direction']} (p={p_val:.3g})" if p_val is not None else wilc["direction"]
        status = check_result["results"][scenario_id]["status"]
        lines.append(
            f"| {scenario_id} | {entry['category']} | {cold['p50_ms']:.2f}ms | "
            f"{warm['p50_ms']:.2f}ms | {warm['p95_ms']:.2f}ms | {warm['p99_ms']:.2f}ms | "
            f"{warm['max_ms']:.2f}ms | {delta_text} | {wilc_text} | {status} |"
        )
    pending = check_result.get("pending_hardware_scenarios", [])
    if pending:
        lines.append(f"Pending real Omarchy hardware: {', '.join(pending)}")
    lines.append(
        f"Budget check ({check_result['checked_arm']}): "
        f"{'PASS' if check_result['passed'] else 'FAIL'} "
        f"({len(check_result['passed_scenarios'])} passed, "
        f"{len(check_result['failed_scenarios'])} failed, "
        f"{len(pending)} pending)"
    )
    return "\n".join(lines)


def _write_json_atomic_new(destination: Path, document: dict[str, Any]) -> None:
    payload = (json.dumps(document, indent=2, sort_keys=True) + "\n").encode("utf-8")
    destination.parent.mkdir(parents=True, exist_ok=True)
    descriptor = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "wb") as output:
        output.write(payload)
        output.flush()
        os.fsync(output.fileno())


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-dir", type=Path, default=DEFAULT_BASELINE, help="preserved baseline directory with receipt.json, execute and ten programs")
    parser.add_argument("--candidate-binary", type=Path, default=None, help="final release candidate Execute binary")
    parser.add_argument("--report", type=Path, default=None, help="fresh benchmarks/omarchy-success-<label>.json output path")
    parser.add_argument("--samples", type=int, default=DEFAULT_SAMPLES)
    parser.add_argument("--warmups", type=int, default=DEFAULT_WARMUPS)
    parser.add_argument("--final-release-build-confirmed", action="store_true", help="root-task release gate: confirm this exact candidate build is ready")
    parser.add_argument("--measurement-window-idle", action="store_true", help="confirm builds, tests and other benchmarks have stopped")
    # Desktop-perceived keybinding-to-action latency benchmark flags (issue #438).
    parser.add_argument("--desktop-latency", action="store_true", help="run the desktop-perceived keybinding-to-action latency benchmark")
    parser.add_argument("--dry-run", action="store_true", help="use deterministic mock command runner (marks hardware-only measurements pending)")
    parser.add_argument("--json-out", type=Path, default=None, help="output path for --desktop-latency JSON report")
    parser.add_argument("--command-map", type=Path, default=None, help="JSON mapping scenario id to {cold, warm, bash?} command arrays for live runs")
    parser.add_argument("--scenario", dest="scenarios", action="append", default=None, help="filter keybinding scenario id (repeatable)")
    parser.add_argument("--include-bash", action="store_true", help="also sample a paired bash arm in --desktop-latency mode")
    parser.add_argument("--budget-tier", choices=sorted(PERCEPTUAL_BUDGETS_MS), default=None, help="perceptual latency budget tier override")
    parser.add_argument("--budget-p50-ms", type=float, default=None, help="override p50 latency budget in ms (strict <)")
    parser.add_argument("--budget-p95-ms", type=float, default=None, help="override p95 latency budget in ms (strict <)")
    parser.add_argument("--budget-p99-ms", type=float, default=None, help="override p99 latency budget in ms (strict <)")
    parser.add_argument("--budget-max-ms", type=float, default=None, help="override max latency budget in ms (strict <)")
    parser.add_argument("--check-budget", type=Path, default=None, metavar="REPORT.json", help="evaluate an existing desktop-latency report JSON against perceptual budgets")
    parser.add_argument("--check-arm", choices=("warm", "cold", "both"), default="warm", help="arm(s) to evaluate against perceptual budgets (default: warm)")
    parser.add_argument("--require-budget", action="store_true", help="exit 1 if any evaluated scenario violates its perceptual budget")
    parser.add_argument("--fail-on-pending", action="store_true", help="exit 1 when hardware-only scenarios remain pending_hardware")
    parser.add_argument("--seed", type=int, default=DEFAULT_DRY_RUN_SEED, help="deterministic seed for --dry-run synthetic runner")
    args = parser.parse_args(argv)

    if args.check_budget is not None:
        try:
            report_data = json.loads(args.check_budget.read_text(encoding="utf-8"))
            check_result = check_report_budgets(
                report_data,
                arm=args.check_arm,
                budget_tier=args.budget_tier,
                p50_ms=args.budget_p50_ms,
                p95_ms=args.budget_p95_ms,
                p99_ms=args.budget_p99_ms,
                max_ms=args.budget_max_ms,
                fail_on_pending=args.fail_on_pending,
            )
            print(format_desktop_latency_summary(report_data, check_result))
            return 0 if check_result["passed"] else 1
        except (OSError, ValueError, json.JSONDecodeError) as error:
            print(f"Budget check failed: {error}", file=sys.stderr)
            return 2

    if args.desktop_latency or args.dry_run:
        try:
            command_map = None
            if args.command_map is not None:
                command_map = json.loads(args.command_map.read_text(encoding="utf-8"))
            report = run_desktop_latency_benchmark(
                samples=args.samples,
                warmups=args.warmups,
                dry_run=args.dry_run,
                command_map=command_map,
                scenario_ids=args.scenarios,
                include_bash=args.include_bash,
                budget_tier=args.budget_tier,
                budget_p50_ms=args.budget_p50_ms,
                budget_p95_ms=args.budget_p95_ms,
                budget_p99_ms=args.budget_p99_ms,
                budget_max_ms=args.budget_max_ms,
                seed=args.seed,
                check_arm=args.check_arm,
            )
            check_result = check_report_budgets(
                report,
                arm=args.check_arm,
                budget_tier=args.budget_tier,
                p50_ms=args.budget_p50_ms,
                p95_ms=args.budget_p95_ms,
                p99_ms=args.budget_p99_ms,
                max_ms=args.budget_max_ms,
                fail_on_pending=args.fail_on_pending,
            )
            if args.json_out is not None:
                destination = args.json_out
                payload = json.dumps(report, indent=2, sort_keys=True) + "\n"
                destination.parent.mkdir(parents=True, exist_ok=True)
                destination.write_text(payload, encoding="utf-8")
                print(f"Wrote {destination}")
            print(format_desktop_latency_summary(report, check_result))
            if (args.require_budget or args.fail_on_pending) and not check_result["passed"]:
                return 1
            return 0
        except (AssertionError, OSError, RuntimeError, ValueError, json.JSONDecodeError) as error:
            print(f"Desktop latency benchmark failed: {error}", file=sys.stderr)
            return 1

    if args.candidate_binary is None:
        parser.error("--candidate-binary is required in paired success mode")
    if args.report is None:
        parser.error("--report is required in paired success mode")

    try:
        report = run_benchmark(args)
        destination = validate_report_path(args.report)
        _write_json_atomic_new(destination, report)
        print(f"Wrote {destination}")
        return 0
    except (AssertionError, FileExistsError, OSError, RuntimeError, ValueError, json.JSONDecodeError) as error:
        print(f"Omarchy success benchmark failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
