#!/usr/bin/env python3
"""Global allocator trial harness for Linux glibc and musl builds (issue #302).

Compares the default ``system`` allocator against candidate global allocators
(``mimalloc``, ``snmalloc``, ``rpmalloc``, ``jemalloc``) across ``glibc`` and
``musl`` targets on Linux ``x86_64`` and ``aarch64`` by invoking or evaluating
reports from ``tools/bash_compare.py``.

Measurements collected per ``(libc, arch, allocator)`` cell:
  - Per-scenario median wall-clock time (ms) and geometric-mean ratio/speedup
  - Startup RSS (KiB, from the ``startup`` scenario via GNU ``time -f %M``)
  - Peak RSS (KiB, max across all measured scenarios)
  - Binary size (bytes, from ``bash_compare.py`` ``sizes.execute`` or stat)

Acceptance rule:
  Keep ``system`` unless a candidate achieves at least the minimum geomean
  wall-time speedup without exceeding startup RSS, peak RSS, binary size, or
  per-scenario regression budgets.

This tool does NOT modify ``Cargo.toml``, ``Cargo.lock``, or CI workflows, and
does not fetch crates from the network. Python 3.9+, standard library only.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import math
import platform
import re
import shlex
import shutil
import subprocess
import sys
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

SCHEMA_VERSION = 1
REPO_ROOT = Path(__file__).resolve().parents[1]
BASH_COMPARE_PATH = REPO_ROOT / "tools" / "bash_compare.py"
DEFAULT_CARGO_LOCK = REPO_ROOT / "Cargo.lock"

ALLOCATORS: tuple[str, ...] = ("system", "mimalloc", "snmalloc", "rpmalloc", "jemalloc")
CANDIDATE_ALLOCATORS: tuple[str, ...] = ("mimalloc", "snmalloc", "rpmalloc", "jemalloc")
LIBC_TARGETS: tuple[str, ...] = ("glibc", "musl")
ARCHES: tuple[str, ...] = ("x86_64", "aarch64")

TARGET_TRIPLES: dict[tuple[str, str], str] = {
    ("glibc", "x86_64"): "x86_64-unknown-linux-gnu",
    ("glibc", "aarch64"): "aarch64-unknown-linux-gnu",
    ("musl", "x86_64"): "x86_64-unknown-linux-musl",
    ("musl", "aarch64"): "aarch64-unknown-linux-musl",
}

DEFAULT_STARTUP_SCENARIO = "startup"
DEFAULT_SCENARIOS: tuple[str, ...] = (
    "startup",
    "builtin_loop",
    "spawn_loop",
    "text_upper",
    "text_replace",
    "read_10k_lines",
    "json_get",
    "json_filter_map",
    "jsonl_parse",
    "csv_parse",
)

DEFAULT_RUNS = 7
DEFAULT_WARMUP = 1
DEFAULT_MAX_RUNTIME_SECONDS = 285.0
DEFAULT_MIN_SPEEDUP_PCT = 5.0
DEFAULT_MAX_STARTUP_RSS_GROWTH_PCT = 5.0
DEFAULT_MAX_PEAK_RSS_GROWTH_PCT = 10.0
DEFAULT_MAX_SIZE_GROWTH_PCT = 10.0
DEFAULT_MAX_SCENARIO_REGRESSION_PCT = 5.0

KNOWN_EXTERNAL_ALLOCATOR_CRATES: tuple[str, ...] = (
    "mimalloc",
    "libmimalloc-sys",
    "snmalloc-rs",
    "snmalloc-sys",
    "rpmalloc",
    "rpmalloc-sys",
    "tikv-jemallocator",
    "tikv-jemalloc-sys",
    "jemallocator",
    "jemalloc-sys",
    "talc",
)
KNOWN_ARENA_ONLY_CRATES: tuple[str, ...] = ("bumpalo",)

RunnerFn = Callable[[Sequence[str]], int]


@dataclass(frozen=True)
class AllocatorSpec:
    """Metadata describing a baseline or candidate global allocator."""

    name: str
    crate: str | None
    sys_crate: str | None
    proposed_feature: str | None
    language: str
    requires_c_toolchain: bool
    requires_cpp_toolchain: bool
    requires_cmake: bool
    requires_make: bool
    license_note: str
    musl_notes: str

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "crate": self.crate,
            "sys_crate": self.sys_crate,
            "proposed_feature": self.proposed_feature,
            "language": self.language,
            "requires_c_toolchain": self.requires_c_toolchain,
            "requires_cpp_toolchain": self.requires_cpp_toolchain,
            "requires_cmake": self.requires_cmake,
            "requires_make": self.requires_make,
            "license_note": self.license_note,
            "musl_notes": self.musl_notes,
        }


ALLOCATOR_SPECS: dict[str, AllocatorSpec] = {
    "system": AllocatorSpec(
        name="system",
        crate=None,
        sys_crate=None,
        proposed_feature=None,
        language="platform libc",
        requires_c_toolchain=False,
        requires_cpp_toolchain=False,
        requires_cmake=False,
        requires_make=False,
        license_note="platform libc (glibc / musl)",
        musl_notes="Current baseline; static musl uses musl's default allocator (mallocng) with no extra C toolchain.",
    ),
    "mimalloc": AllocatorSpec(
        name="mimalloc",
        crate="mimalloc",
        sys_crate="libmimalloc-sys",
        proposed_feature="alloc-mimalloc",
        language="C",
        requires_c_toolchain=True,
        requires_cpp_toolchain=False,
        requires_cmake=False,
        requires_make=False,
        license_note="MIT",
        musl_notes="Compiles C sources via cc; static musl requires musl-gcc or target-prefixed CC_<target> and TLS/pthread checks.",
    ),
    "snmalloc": AllocatorSpec(
        name="snmalloc",
        crate="snmalloc-rs",
        sys_crate="snmalloc-sys",
        proposed_feature="alloc-snmalloc",
        language="C++17",
        requires_c_toolchain=True,
        requires_cpp_toolchain=True,
        requires_cmake=True,
        requires_make=False,
        license_note="MIT",
        musl_notes="Requires C++17 compiler and CMake; static musl cross-builds risk libstdc++/libc++ linkage and binary-size growth.",
    ),
    "rpmalloc": AllocatorSpec(
        name="rpmalloc",
        crate="rpmalloc",
        sys_crate="rpmalloc-sys",
        proposed_feature="alloc-rpmalloc",
        language="C",
        requires_c_toolchain=True,
        requires_cpp_toolchain=False,
        requires_cmake=False,
        requires_make=False,
        license_note="Public Domain / MIT",
        musl_notes="Compact C build via cc; requires musl-gcc or CC_<target> and thread-teardown verification on musl.",
    ),
    "jemalloc": AllocatorSpec(
        name="jemalloc",
        crate="tikv-jemallocator",
        sys_crate="tikv-jemalloc-sys",
        proposed_feature="alloc-jemalloc",
        language="C",
        requires_c_toolchain=True,
        requires_cpp_toolchain=False,
        requires_cmake=False,
        requires_make=True,
        license_note="MIT/Apache-2.0 (wrapper) + BSD-2-Clause (jemalloc)",
        musl_notes="Autotools/make C build; sensitive to cross-compilation CC flags, arena RSS overhead, and binary size growth on musl.",
    ),
}


@dataclass(frozen=True)
class GateBudgets:
    """Acceptance thresholds for promoting a candidate over system."""

    min_speedup_pct: float = DEFAULT_MIN_SPEEDUP_PCT
    max_startup_rss_growth_pct: float = DEFAULT_MAX_STARTUP_RSS_GROWTH_PCT
    max_peak_rss_growth_pct: float = DEFAULT_MAX_PEAK_RSS_GROWTH_PCT
    max_size_growth_pct: float = DEFAULT_MAX_SIZE_GROWTH_PCT
    max_scenario_regression_pct: float | None = DEFAULT_MAX_SCENARIO_REGRESSION_PCT
    require_rss: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "min_speedup_pct": self.min_speedup_pct,
            "max_startup_rss_growth_pct": self.max_startup_rss_growth_pct,
            "max_peak_rss_growth_pct": self.max_peak_rss_growth_pct,
            "max_size_growth_pct": self.max_size_growth_pct,
            "max_scenario_regression_pct": self.max_scenario_regression_pct,
            "require_rss": self.require_rss,
        }


@dataclass(frozen=True)
class ArtifactSpec:
    """Parsed CLI artifact specification for a binary or bash_compare JSON report."""

    libc: str
    arch: str
    allocator: str
    path: Path

    @property
    def target(self) -> str:
        return target_triple(self.libc, self.arch)

    @property
    def cell_key(self) -> tuple[str, str]:
        return (self.libc, self.arch)

    def to_dict(self) -> dict[str, Any]:
        return {
            "libc": self.libc,
            "arch": self.arch,
            "target": self.target,
            "allocator": self.allocator,
            "path": str(self.path),
        }


def normalize_arch(raw: str) -> str:
    """Normalize a host or CLI architecture label to ``x86_64`` or ``aarch64``."""
    lowered = raw.strip().lower()
    if lowered in ("x86_64", "amd64", "x64"):
        return "x86_64"
    if lowered in ("aarch64", "arm64"):
        return "aarch64"
    raise ValueError(
        f"unsupported architecture {raw!r}; choose from {', '.join(ARCHES)}"
    )


def default_host_arch() -> str:
    """Return normalized host arch if supported, else ``x86_64``."""
    try:
        return normalize_arch(platform.machine())
    except ValueError:
        return "x86_64"


def validate_libc(libc: str) -> str:
    """Validate and normalize a libc label."""
    lowered = libc.strip().lower()
    if lowered not in LIBC_TARGETS:
        raise ValueError(
            f"unsupported libc {libc!r}; choose from {', '.join(LIBC_TARGETS)}"
        )
    return lowered


def validate_allocator(allocator: str) -> str:
    """Validate and normalize an allocator name."""
    lowered = allocator.strip().lower()
    if lowered not in ALLOCATORS:
        raise ValueError(
            f"unsupported allocator {allocator!r}; choose from {', '.join(ALLOCATORS)}"
        )
    return lowered


def target_triple(libc: str, arch: str) -> str:
    """Return the Rust target triple for a ``(libc, arch)`` pair."""
    norm_libc = validate_libc(libc)
    norm_arch = normalize_arch(arch)
    return TARGET_TRIPLES[(norm_libc, norm_arch)]


def parse_artifact_spec(
    raw: str,
    *,
    default_libc: str = "glibc",
    default_arch: str | None = None,
) -> ArtifactSpec:
    """Parse ``[LIBC[/ARCH]:]ALLOCATOR=PATH`` into an ``ArtifactSpec``."""
    if "=" not in raw:
        raise ValueError(
            f"artifact spec must be [LIBC[/ARCH]:]ALLOCATOR=PATH, got {raw!r}"
        )
    lhs, rhs = raw.split("=", 1)
    path_str = rhs.strip()
    if not path_str:
        raise ValueError(f"artifact path cannot be empty in {raw!r}")

    libc = default_libc
    arch = default_arch if default_arch is not None else default_host_arch()
    if ":" in lhs:
        target_part, alloc_part = lhs.split(":", 1)
        target_part = target_part.strip()
        if not target_part:
            raise ValueError(f"empty target qualifier in {raw!r}")
        if "/" in target_part:
            raw_libc, raw_arch = target_part.split("/", 1)
            libc = validate_libc(raw_libc)
            arch = normalize_arch(raw_arch)
        else:
            libc = validate_libc(target_part)
    else:
        alloc_part = lhs

    allocator = validate_allocator(alloc_part)
    # Ensure pair is valid even when default values were passed.
    libc = validate_libc(libc)
    arch = normalize_arch(arch)
    return ArtifactSpec(libc=libc, arch=arch, allocator=allocator, path=Path(path_str))


def load_known_scenarios(bash_compare_path: Path = BASH_COMPARE_PATH) -> tuple[str, ...]:
    """Read scenario keys from ``tools/bash_compare.py`` without running it."""
    if not bash_compare_path.is_file():
        return DEFAULT_SCENARIOS
    try:
        spec = importlib.util.spec_from_file_location(
            "_allocator_trial_bash_compare", bash_compare_path
        )
        if spec is None or spec.loader is None:
            return DEFAULT_SCENARIOS
        module = importlib.util.module_from_spec(spec)
        # Ensure dataclasses in bash_compare can resolve annotations cleanly.
        sys.modules.setdefault(spec.name, module)
        spec.loader.exec_module(module)
        scenarios = getattr(module, "SCENARIOS", ())
        keys = tuple(str(item.key) for item in scenarios if getattr(item, "key", None))
        return keys or DEFAULT_SCENARIOS
    except Exception:
        return DEFAULT_SCENARIOS


def check_cargo_lock_status(cargo_lock_path: Path = DEFAULT_CARGO_LOCK) -> dict[str, Any]:
    """Inspect ``Cargo.lock`` (offline, read-only) for allocator crate availability."""
    if not cargo_lock_path.is_file():
        return {
            "cargo_lock_path": str(cargo_lock_path),
            "present": False,
            "locked_global_allocators": {},
            "locked_arena_crates": {},
            "offline_locked_ready": False,
            "candidates": {
                name: {
                    "crate": ALLOCATOR_SPECS[name].crate,
                    "sys_crate": ALLOCATOR_SPECS[name].sys_crate,
                    "locked": False,
                    "version": None,
                }
                for name in CANDIDATE_ALLOCATORS
            },
            "note": "Cargo.lock not found; cannot verify locked allocator crates.",
        }

    text = cargo_lock_path.read_text(encoding="utf-8")
    packages: dict[str, list[str]] = {}
    current_name: str | None = None
    for line in text.splitlines():
        stripped = line.strip()
        if stripped == "[[package]]":
            current_name = None
            continue
        name_match = re.match(r'^name\s*=\s*"([^"]+)"\s*$', stripped)
        if name_match:
            current_name = name_match.group(1)
            packages.setdefault(current_name, [])
            continue
        if current_name is not None:
            ver_match = re.match(r'^version\s*=\s*"([^"]+)"\s*$', stripped)
            if ver_match:
                packages[current_name].append(ver_match.group(1))
                current_name = None

    locked_global = {
        name: sorted(packages[name])
        for name in KNOWN_EXTERNAL_ALLOCATOR_CRATES
        if name in packages
    }
    locked_arena = {
        name: sorted(packages[name])
        for name in KNOWN_ARENA_ONLY_CRATES
        if name in packages
    }
    candidates: dict[str, dict[str, Any]] = {}
    for name in CANDIDATE_ALLOCATORS:
        spec = ALLOCATOR_SPECS[name]
        crate_versions = packages.get(spec.crate or "", [])
        sys_versions = packages.get(spec.sys_crate or "", [])
        candidates[name] = {
            "crate": spec.crate,
            "sys_crate": spec.sys_crate,
            "locked": bool(crate_versions),
            "versions": sorted(crate_versions),
            "sys_locked": bool(sys_versions),
            "sys_versions": sorted(sys_versions),
        }

    ready = any(entry["locked"] for entry in candidates.values())
    if ready:
        note = "One or more candidate global allocator crates are present in Cargo.lock."
    else:
        arena_part = (
            f" Only arena crate(s) {', '.join(sorted(locked_arena))} are locked "
            "(not a drop-in #[global_allocator])."
            if locked_arena
            else ""
        )
        note = (
            "No external global allocator crate is locked in Cargo.lock; "
            "offline --locked builds can only use the system allocator."
            + arena_part
        )

    return {
        "cargo_lock_path": str(cargo_lock_path),
        "present": True,
        "locked_global_allocators": locked_global,
        "locked_arena_crates": locked_arena,
        "offline_locked_ready": ready,
        "candidates": candidates,
        "note": note,
    }


def detect_toolchain() -> dict[str, Any]:
    """Probe local compiler, C/C++ build tools, and measurement helpers (read-only)."""
    tools = {
        "cargo": shutil.which("cargo"),
        "rustc": shutil.which("rustc"),
        "cc": shutil.which("cc") or shutil.which("gcc") or shutil.which("clang"),
        "cxx": shutil.which("c++") or shutil.which("g++") or shutil.which("clang++"),
        "musl_gcc": shutil.which("musl-gcc"),
        "cmake": shutil.which("cmake"),
        "make": shutil.which("make"),
        "size": shutil.which("size"),
        "perf": shutil.which("perf"),
        "valgrind": shutil.which("valgrind"),
    }
    gnu_time_path: str | None = None
    candidate = Path("/usr/bin/time")
    if sys.platform == "linux" and candidate.is_file():
        try:
            probe = subprocess.run(
                [str(candidate), "--version"],
                capture_output=True,
                text=True,
                check=False,
            )
            if probe.returncode == 0 and "gnu time" in f"{probe.stdout}\n{probe.stderr}".casefold():
                gnu_time_path = str(candidate)
        except OSError:
            gnu_time_path = None
    tools["gnu_time"] = gnu_time_path

    return {
        "host_os": platform.system(),
        "host_machine": platform.machine(),
        "tools": tools,
        "rss_measurement_available": gnu_time_path is not None,
    }


def build_matrix(
    libcs: Sequence[str],
    arches: Sequence[str],
    allocators: Sequence[str],
) -> list[dict[str, Any]]:
    """Build deterministic ``(libc, arch, allocator)`` trial matrix rows."""
    norm_libcs = [validate_libc(x) for x in libcs]
    norm_arches = [normalize_arch(x) for x in arches]
    norm_allocs = [validate_allocator(x) for x in allocators]
    ordered_libcs = [x for x in LIBC_TARGETS if x in norm_libcs]
    ordered_arches = [x for x in ARCHES if x in norm_arches]
    ordered_allocs = [x for x in ALLOCATORS if x in norm_allocs]

    rows: list[dict[str, Any]] = []
    for libc in ordered_libcs:
        for arch in ordered_arches:
            triple = target_triple(libc, arch)
            for allocator in ordered_allocs:
                spec = ALLOCATOR_SPECS[allocator]
                cmd = ["cargo", "build", "--locked", "--release", "--bin", "execute", "--target", triple]
                if spec.proposed_feature:
                    cmd.extend(["--features", spec.proposed_feature])
                rows.append(
                    {
                        "libc": libc,
                        "arch": arch,
                        "target": triple,
                        "allocator": allocator,
                        "crate": spec.crate,
                        "proposed_feature": spec.proposed_feature,
                        "requires_c_toolchain": spec.requires_c_toolchain,
                        "requires_cpp_toolchain": spec.requires_cpp_toolchain,
                        "requires_cmake": spec.requires_cmake,
                        "requires_make": spec.requires_make,
                        "proposed_build_command": " ".join(shlex.quote(part) for part in cmd),
                    }
                )
    return rows


def bash_compare_command(
    binary: Path,
    *,
    json_out: Path,
    scenarios: Sequence[str] = DEFAULT_SCENARIOS,
    manifest_dir: Path | None = None,
    runs: int = DEFAULT_RUNS,
    warmup: int = DEFAULT_WARMUP,
    max_runtime_seconds: float = DEFAULT_MAX_RUNTIME_SECONDS,
    bash: str | None = None,
    dash: str | None = None,
    instructions_backend: str = "auto",
    source_revision: str | None = None,
    bash_compare_path: Path = BASH_COMPARE_PATH,
    python_executable: str = sys.executable,
) -> list[str]:
    """Construct the exact ``tools/bash_compare.py`` invocation for a binary."""
    cmd = [python_executable, str(bash_compare_path), str(binary)]
    if manifest_dir is not None:
        cmd.extend(["--manifest-dir", str(manifest_dir)])
    if bash:
        cmd.extend(["--bash", bash])
    if dash:
        cmd.extend(["--dash", dash])
    cmd.extend(
        [
            "--runs",
            str(runs),
            "--warmup",
            str(warmup),
            "--instructions-backend",
            instructions_backend,
            "--max-runtime-seconds",
            str(max_runtime_seconds),
        ]
    )
    if source_revision:
        cmd.extend(["--source-revision", source_revision])
    for scenario in scenarios:
        cmd.extend(["--only", scenario])
    cmd.extend(["--json-out", str(json_out)])
    return cmd


def _default_subprocess_runner(command: Sequence[str]) -> int:
    completed = subprocess.run(list(command), check=False)
    return int(completed.returncode)


def _finite_nonneg(value: Any) -> float | None:
    if value is None or isinstance(value, bool):
        return None
    try:
        num = float(value)
    except (TypeError, ValueError):
        return None
    if not math.isfinite(num) or num < 0.0:
        return None
    return num


def _finite_pos(value: Any) -> float | None:
    num = _finite_nonneg(value)
    if num is None or num <= 0.0:
        return None
    return num


def geometric_mean(values: Sequence[float]) -> float | None:
    """Return the geometric mean of positive finite numbers, or None when empty."""
    positive = [v for v in (_finite_pos(x) for x in values) if v is not None]
    if not positive:
        return None
    first = positive[0]
    if all(v == first for v in positive):
        return first
    return math.exp(math.fsum(math.log(v) for v in positive) / len(positive))


def pct_delta(candidate: float | None, baseline: float | None) -> float | None:
    """Return ``((candidate - baseline) / baseline) * 100`` or None if undefined."""
    cand = _finite_nonneg(candidate)
    base = _finite_pos(baseline)
    if cand is None or base is None:
        return None
    return ((cand - base) / base) * 100.0


def extract_metrics(
    report: Mapping[str, Any],
    *,
    binary_path: Path | None = None,
    startup_scenario: str = DEFAULT_STARTUP_SCENARIO,
) -> dict[str, Any]:
    """Extract normalized timing, startup RSS, peak RSS, and binary size metrics.

    Expects a JSON report produced by ``tools/bash_compare.py``.
    """
    raw_results = report.get("results")
    if not isinstance(raw_results, list):
        raise ValueError("bash_compare report is missing a 'results' list")

    scenarios: dict[str, dict[str, Any]] = {}
    rss_values: list[float] = []
    for row in raw_results:
        if not isinstance(row, Mapping):
            continue
        key = row.get("key")
        exec_arm = row.get("execute")
        if not isinstance(key, str) or not isinstance(exec_arm, Mapping):
            continue
        rss_kb = _finite_nonneg(exec_arm.get("max_rss_kb"))
        if rss_kb is not None:
            rss_values.append(rss_kb)
        scenarios[key] = {
            "group": row.get("group"),
            "label": row.get("label", key),
            "median_ms": _finite_nonneg(exec_arm.get("median_ms")),
            "min_ms": _finite_nonneg(exec_arm.get("min_ms")),
            "max_rss_kb": rss_kb,
            "median_instructions": _finite_nonneg(exec_arm.get("median_instructions")),
            "median_ci_low_ms": _finite_nonneg(exec_arm.get("median_ci_low_ms")),
            "median_ci_high_ms": _finite_nonneg(exec_arm.get("median_ci_high_ms")),
        }

    startup = scenarios.get(startup_scenario)
    startup_ms = startup["median_ms"] if startup else None
    startup_rss_kb = startup["max_rss_kb"] if startup else None
    peak_rss_kb = max(rss_values) if rss_values else None

    sizes = report.get("sizes") if isinstance(report.get("sizes"), Mapping) else {}
    binary_size_bytes: int | None = None
    raw_size = sizes.get("execute")
    if raw_size is not None and not isinstance(raw_size, bool):
        try:
            size_int = int(raw_size)
            if size_int >= 0:
                binary_size_bytes = size_int
        except (TypeError, ValueError):
            binary_size_bytes = None
    if binary_size_bytes is None and binary_path is not None and binary_path.is_file():
        binary_size_bytes = binary_path.stat().st_size

    metadata = report.get("metadata") if isinstance(report.get("metadata"), Mapping) else {}
    return {
        "scenarios": scenarios,
        "scenario_count": len(scenarios),
        "startup_scenario": startup_scenario,
        "startup_ms": startup_ms,
        "startup_rss_kb": startup_rss_kb,
        "peak_rss_kb": peak_rss_kb,
        "binary_size_bytes": binary_size_bytes,
        "metadata": {
            "source_revision": metadata.get("source_revision"),
            "machine": metadata.get("machine"),
            "platform": metadata.get("platform"),
            "instructions_backend": metadata.get("instructions_backend"),
            "execute_sha256": metadata.get("execute_sha256"),
        },
    }


def _budget_check(
    name: str,
    *,
    actual: float | None,
    threshold: float,
    mode: str,
    unit: str,
    require_when_missing: bool,
    detail_label: str,
) -> dict[str, Any]:
    if actual is None:
        passed = not require_when_missing
        status = "missing-fail" if require_when_missing else "unavailable"
        detail = (
            f"{detail_label} unavailable (required)"
            if require_when_missing
            else f"{detail_label} unavailable (not enforced)"
        )
        return {
            "name": name,
            "status": status,
            "passed": passed,
            "actual": None,
            "threshold": threshold,
            "unit": unit,
            "detail": detail,
        }
    if mode == "min":
        passed = actual >= threshold
        comparator = ">="
    else:
        passed = actual <= threshold
        comparator = "<="
    return {
        "name": name,
        "status": "pass" if passed else "fail",
        "passed": passed,
        "actual": actual,
        "threshold": threshold,
        "unit": unit,
        "detail": f"{detail_label} {actual:+.2f}{unit} (gate {comparator} {threshold:+.2f}{unit})",
    }


def compare_allocator_to_system(
    system_metrics: Mapping[str, Any],
    candidate_metrics: Mapping[str, Any],
    *,
    allocator: str,
    libc: str,
    arch: str,
    budgets: GateBudgets,
) -> dict[str, Any]:
    """Compare one candidate allocator's metrics against ``system`` and apply gates."""
    norm_alloc = validate_allocator(allocator)
    norm_libc = validate_libc(libc)
    norm_arch = normalize_arch(arch)
    triple = target_triple(norm_libc, norm_arch)

    base_scenarios = system_metrics.get("scenarios") or {}
    cand_scenarios = candidate_metrics.get("scenarios") or {}
    common_keys = sorted(set(base_scenarios.keys()) & set(cand_scenarios.keys()))

    scenario_comparisons: dict[str, dict[str, Any]] = {}
    time_ratios: list[float] = []
    worst_reg_pct: float | None = None
    worst_reg_key: str | None = None

    for key in common_keys:
        base_row = base_scenarios[key]
        cand_row = cand_scenarios[key]
        base_ms = _finite_nonneg(base_row.get("median_ms"))
        cand_ms = _finite_nonneg(cand_row.get("median_ms"))
        delta_ms = (cand_ms - base_ms) if (base_ms is not None and cand_ms is not None) else None
        delta_pct = pct_delta(cand_ms, base_ms)
        speedup_pct = ((base_ms - cand_ms) / base_ms * 100.0) if (base_ms and cand_ms is not None) else None
        ratio = (cand_ms / base_ms) if (base_ms and cand_ms is not None and cand_ms > 0.0) else None
        if ratio is not None:
            time_ratios.append(ratio)
        if delta_pct is not None and (worst_reg_pct is None or delta_pct > worst_reg_pct):
            worst_reg_pct = delta_pct
            worst_reg_key = key

        base_rss = _finite_nonneg(base_row.get("max_rss_kb"))
        cand_rss = _finite_nonneg(cand_row.get("max_rss_kb"))
        scenario_comparisons[key] = {
            "baseline_ms": base_ms,
            "candidate_ms": cand_ms,
            "delta_ms": delta_ms,
            "delta_pct": delta_pct,
            "speedup_pct": speedup_pct,
            "time_ratio": ratio,
            "baseline_rss_kb": base_rss,
            "candidate_rss_kb": cand_rss,
            "rss_delta_kb": (cand_rss - base_rss) if (base_rss is not None and cand_rss is not None) else None,
            "rss_delta_pct": pct_delta(cand_rss, base_rss),
            "baseline_instructions": _finite_nonneg(base_row.get("median_instructions")),
            "candidate_instructions": _finite_nonneg(cand_row.get("median_instructions")),
        }

    geomean_time_ratio = geometric_mean(time_ratios)
    geomean_speedup_pct = (
        (1.0 - geomean_time_ratio) * 100.0 if geomean_time_ratio is not None else None
    )
    geomean_speedup_factor = (
        (1.0 / geomean_time_ratio) if geomean_time_ratio is not None else None
    )

    base_startup_rss = _finite_nonneg(system_metrics.get("startup_rss_kb"))
    cand_startup_rss = _finite_nonneg(candidate_metrics.get("startup_rss_kb"))
    startup_rss_delta_kb = (
        cand_startup_rss - base_startup_rss
        if (base_startup_rss is not None and cand_startup_rss is not None)
        else None
    )
    startup_rss_delta_pct = pct_delta(cand_startup_rss, base_startup_rss)

    base_peak_rss = _finite_nonneg(system_metrics.get("peak_rss_kb"))
    cand_peak_rss = _finite_nonneg(candidate_metrics.get("peak_rss_kb"))
    peak_rss_delta_kb = (
        cand_peak_rss - base_peak_rss
        if (base_peak_rss is not None and cand_peak_rss is not None)
        else None
    )
    peak_rss_delta_pct = pct_delta(cand_peak_rss, base_peak_rss)

    base_size = system_metrics.get("binary_size_bytes")
    cand_size = candidate_metrics.get("binary_size_bytes")
    size_delta_bytes = (
        int(cand_size) - int(base_size)
        if (base_size is not None and cand_size is not None)
        else None
    )
    size_delta_pct = pct_delta(cand_size, base_size)

    checks: list[dict[str, Any]] = [
        _budget_check(
            "time_win",
            actual=geomean_speedup_pct,
            threshold=budgets.min_speedup_pct,
            mode="min",
            unit="%",
            require_when_missing=True,
            detail_label="geomean speedup",
        ),
        _budget_check(
            "startup_rss_budget",
            actual=startup_rss_delta_pct,
            threshold=budgets.max_startup_rss_growth_pct,
            mode="max",
            unit="%",
            require_when_missing=budgets.require_rss,
            detail_label="startup RSS delta",
        ),
        _budget_check(
            "peak_rss_budget",
            actual=peak_rss_delta_pct,
            threshold=budgets.max_peak_rss_growth_pct,
            mode="max",
            unit="%",
            require_when_missing=budgets.require_rss,
            detail_label="peak RSS delta",
        ),
        _budget_check(
            "binary_size_budget",
            actual=size_delta_pct,
            threshold=budgets.max_size_growth_pct,
            mode="max",
            unit="%",
            require_when_missing=True,
            detail_label="binary size delta",
        ),
    ]
    if budgets.max_scenario_regression_pct is not None:
        reg_label = (
            f"worst scenario regression ({worst_reg_key})"
            if worst_reg_key
            else "worst scenario regression"
        )
        checks.append(
            _budget_check(
                "scenario_regression_budget",
                actual=worst_reg_pct,
                threshold=budgets.max_scenario_regression_pct,
                mode="max",
                unit="%",
                require_when_missing=True,
                detail_label=reg_label,
            )
        )

    failed_checks = [check["name"] for check in checks if not check["passed"]]
    passed = not failed_checks
    decision = "adopt" if passed else "keep-system"
    reasons = [check["detail"] for check in checks if not check["passed"]]
    if passed and geomean_speedup_pct is not None:
        reasons = [
            f"wins on time ({geomean_speedup_pct:+.2f}% geomean speedup) within RSS, size, and regression budgets"
        ]

    return {
        "libc": norm_libc,
        "arch": norm_arch,
        "target": triple,
        "allocator": norm_alloc,
        "common_scenarios": len(common_keys),
        "geomean_time_ratio": geomean_time_ratio,
        "geomean_speedup_pct": geomean_speedup_pct,
        "geomean_speedup_factor": geomean_speedup_factor,
        "baseline_startup_ms": _finite_nonneg(system_metrics.get("startup_ms")),
        "candidate_startup_ms": _finite_nonneg(candidate_metrics.get("startup_ms")),
        "baseline_startup_rss_kb": base_startup_rss,
        "candidate_startup_rss_kb": cand_startup_rss,
        "startup_rss_delta_kb": startup_rss_delta_kb,
        "startup_rss_delta_pct": startup_rss_delta_pct,
        "baseline_peak_rss_kb": base_peak_rss,
        "candidate_peak_rss_kb": cand_peak_rss,
        "peak_rss_delta_kb": peak_rss_delta_kb,
        "peak_rss_delta_pct": peak_rss_delta_pct,
        "baseline_size_bytes": base_size,
        "candidate_size_bytes": cand_size,
        "size_delta_bytes": size_delta_bytes,
        "size_delta_pct": size_delta_pct,
        "worst_scenario_regression_key": worst_reg_key,
        "worst_scenario_regression_pct": worst_reg_pct,
        "checks": checks,
        "failed_checks": failed_checks,
        "passed": passed,
        "decision": decision,
        "reasons": reasons,
        "scenarios": scenario_comparisons,
    }


def select_target_winner(comparisons: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    """Select the winning allocator for one ``(libc, arch)`` target.

    Default is ``system`` unless at least one candidate has ``decision == "adopt"``.
    Tie-breakers among passing candidates: lowest ``geomean_time_ratio``,
    smallest binary size delta, smallest startup RSS delta, then name.
    """
    passing = [row for row in comparisons if row.get("decision") == "adopt"]
    if not passing:
        return {
            "winner": "system",
            "decision": "keep-system",
            "reason": "no candidate beat system on time within startup RSS, peak RSS, binary size, and regression budgets",
        }

    def sort_key(row: Mapping[str, Any]) -> tuple[float, float, float, str]:
        ratio = row.get("geomean_time_ratio")
        size_delta = row.get("size_delta_bytes")
        rss_delta = row.get("startup_rss_delta_kb")
        return (
            float(ratio) if ratio is not None else math.inf,
            float(size_delta) if size_delta is not None else math.inf,
            float(rss_delta) if rss_delta is not None else math.inf,
            str(row.get("allocator", "")),
        )

    best = min(passing, key=sort_key)
    speedup = best.get("geomean_speedup_pct")
    speedup_text = f"{speedup:+.2f}%" if speedup is not None else "n/a"
    return {
        "winner": best["allocator"],
        "decision": "adopt",
        "reason": f"{best['allocator']} passed all gates ({speedup_text} geomean speedup)",
    }


def _fmt_ms(value: float | None) -> str:
    return "-" if value is None else f"{value:.2f}"


def _fmt_pct(value: float | None) -> str:
    return "-" if value is None else f"{value:+.2f}%"


def _fmt_ratio(value: float | None) -> str:
    return "-" if value is None else f"{value:.3f}x"


def _fmt_kb_delta(value: float | None, delta_pct: float | None) -> str:
    if value is None:
        return "-"
    if delta_pct is None:
        return f"{value:.0f} KiB"
    return f"{value:.0f} KiB ({delta_pct:+.2f}%)"


def _fmt_bytes_delta(value: int | None, delta_pct: float | None) -> str:
    if value is None:
        return "-"
    if delta_pct is None:
        return f"{value:,} B"
    return f"{value:,} B ({delta_pct:+.2f}%)"


def render_markdown_report(report: Mapping[str, Any]) -> str:
    """Render a deterministic GitHub-flavored Markdown allocator-trial report."""
    lines: list[str] = [
        "## Global Allocator Trial Report",
        "",
        f"- **Status:** `{report.get('status', 'unknown')}`",
        f"- **Decision:** `{report.get('decision', 'keep-system')}`",
        f"- **Schema version:** `{report.get('schema_version', SCHEMA_VERSION)}`",
    ]

    lock_status = report.get("cargo_lock_status")
    if isinstance(lock_status, Mapping):
        ready = "yes" if lock_status.get("offline_locked_ready") else "no"
        lines.append(f"- **Offline `--locked` candidate crate available:** `{ready}`")
        if lock_status.get("note"):
            lines.append(f"- **Cargo.lock note:** {lock_status['note']}")

    budgets = report.get("budgets")
    if isinstance(budgets, Mapping):
        reg = budgets.get("max_scenario_regression_pct")
        reg_text = f"{reg:+.2f}%" if reg is not None else "disabled"
        lines.append(
            "- **Acceptance gates:** "
            f"min speedup `{budgets.get('min_speedup_pct', 0.0):+.2f}%`, "
            f"max startup RSS growth `{budgets.get('max_startup_rss_growth_pct', 0.0):+.2f}%`, "
            f"max peak RSS growth `{budgets.get('max_peak_rss_growth_pct', 0.0):+.2f}%`, "
            f"max size growth `{budgets.get('max_size_growth_pct', 0.0):+.2f}%`, "
            f"max scenario regression `{reg_text}`, "
            f"require RSS `{'yes' if budgets.get('require_rss') else 'no'}`"
        )

    targets = report.get("targets") or {}
    if targets:
        lines.extend(
            [
                "",
                "### Candidate Comparison by Target",
                "",
                "| target | libc | arch | allocator | decision | geomean cand/sys | speedup | startup ms | startup RSS | peak RSS | binary size | worst reg |",
                "| --- | --- | --- | --- | --- | ---: | ---: | ---: | --- | --- | --- | ---: |",
            ]
        )
        for target_key in sorted(targets.keys()):
            entry = targets[target_key]
            libc = entry.get("libc", "-")
            arch = entry.get("arch", "-")
            baseline = entry.get("baseline")
            if isinstance(baseline, Mapping):
                lines.append(
                    f"| `{target_key}` | `{libc}` | `{arch}` | `system` | baseline | 1.000x | +0.00% "
                    f"| {_fmt_ms(baseline.get('startup_ms'))} "
                    f"| {_fmt_kb_delta(baseline.get('startup_rss_kb'), None)} "
                    f"| {_fmt_kb_delta(baseline.get('peak_rss_kb'), None)} "
                    f"| {_fmt_bytes_delta(baseline.get('binary_size_bytes'), None)} | - |"
                )
            for row in entry.get("comparisons") or []:
                lines.append(
                    f"| `{target_key}` | `{libc}` | `{arch}` | `{row.get('allocator')}` "
                    f"| `{row.get('decision')}` "
                    f"| {_fmt_ratio(row.get('geomean_time_ratio'))} "
                    f"| {_fmt_pct(row.get('geomean_speedup_pct'))} "
                    f"| {_fmt_ms(row.get('candidate_startup_ms'))} "
                    f"| {_fmt_kb_delta(row.get('candidate_startup_rss_kb'), row.get('startup_rss_delta_pct'))} "
                    f"| {_fmt_kb_delta(row.get('candidate_peak_rss_kb'), row.get('peak_rss_delta_pct'))} "
                    f"| {_fmt_bytes_delta(row.get('candidate_size_bytes'), row.get('size_delta_pct'))} "
                    f"| {_fmt_pct(row.get('worst_scenario_regression_pct'))} |"
                )

        lines.extend(["", "### Target Decisions", ""])
        for target_key in sorted(targets.keys()):
            entry = targets[target_key]
            selection = entry.get("selection") or {}
            lines.append(
                f"- **`{target_key}`:** `{selection.get('decision', 'keep-system')}` "
                f"→ winner `{selection.get('winner', 'system')}` — {selection.get('reason', '')}"
            )
            for row in entry.get("comparisons") or []:
                if not row.get("passed"):
                    failed = "; ".join(row.get("reasons") or [])
                    lines.append(f"  - `{row.get('allocator')}` rejected: {failed}")

        scenario_rows: list[str] = []
        for target_key in sorted(targets.keys()):
            for row in targets[target_key].get("comparisons") or []:
                alloc = row.get("allocator")
                sc_map = row.get("scenarios") or {}
                for sc_key in sorted(sc_map.keys()):
                    sc = sc_map[sc_key]
                    scenario_rows.append(
                        f"| `{target_key}` | `{alloc}` | `{sc_key}` "
                        f"| {_fmt_ms(sc.get('baseline_ms'))} | {_fmt_ms(sc.get('candidate_ms'))} "
                        f"| {_fmt_pct(sc.get('delta_pct'))} "
                        f"| {_fmt_kb_delta(sc.get('candidate_rss_kb'), sc.get('rss_delta_pct'))} |"
                    )
        if scenario_rows:
            lines.extend(
                [
                    "",
                    "### Per-Scenario Breakdown",
                    "",
                    "| target | allocator | scenario | system ms | candidate ms | time delta | candidate RSS |",
                    "| --- | --- | --- | ---: | ---: | ---: | --- |",
                    *scenario_rows,
                ]
            )

    matrix = report.get("matrix")
    if isinstance(matrix, list) and matrix:
        lines.extend(
            [
                "",
                "### Planned Build Matrix",
                "",
                "| target | libc | arch | allocator | crate | proposed feature | C / C++ / CMake / make |",
                "| --- | --- | --- | --- | --- | --- | --- |",
            ]
        )
        for item in matrix:
            flags = "/".join(
                name
                for name, needed in (
                    ("C", item.get("requires_c_toolchain")),
                    ("C++", item.get("requires_cpp_toolchain")),
                    ("CMake", item.get("requires_cmake")),
                    ("make", item.get("requires_make")),
                )
                if needed
            ) or "none"
            lines.append(
                f"| `{item['target']}` | `{item['libc']}` | `{item['arch']}` "
                f"| `{item['allocator']}` | `{item.get('crate') or '-'}` "
                f"| `{item.get('proposed_feature') or '-'}` | {flags} |"
            )

    plan_commands = report.get("planned_commands")
    if isinstance(plan_commands, list) and plan_commands:
        lines.extend(["", "### Planned `bash_compare.py` Commands", ""])
        for cmd in plan_commands:
            lines.append(f"- `{cmd}`")

    notes = report.get("notes") or []
    if notes:
        lines.extend(["", "### Notes", ""])
        for note in notes:
            lines.append(f"- {note}")

    return "\n".join(lines) + "\n"


def _write_outputs(
    report: Mapping[str, Any],
    *,
    json_out: Path | None,
    markdown_out: Path | None,
    stdout_format: str,
) -> None:
    json_text = json.dumps(report, indent=2, sort_keys=False) + "\n"
    md_text = render_markdown_report(report)
    if json_out is not None:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        json_out.write_text(json_text, encoding="utf-8")
    if markdown_out is not None:
        markdown_out.parent.mkdir(parents=True, exist_ok=True)
        markdown_out.write_text(md_text, encoding="utf-8")
    sys.stdout.write(json_text if stdout_format == "json" else md_text)


def _base_report(
    *,
    status: str,
    decision: str,
    budgets: GateBudgets,
    scenarios: Sequence[str],
    runs: int,
    warmup: int,
    cargo_lock_status: Mapping[str, Any],
    toolchain: Mapping[str, Any],
) -> dict[str, Any]:
    tool_sha256 = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "tool_sha256": tool_sha256,
        "status": status,
        "decision": decision,
        "config": {
            "runs": runs,
            "warmup": warmup,
            "scenarios": list(scenarios),
            "startup_scenario": DEFAULT_STARTUP_SCENARIO,
        },
        "budgets": budgets.to_dict(),
        "cargo_lock_status": dict(cargo_lock_status),
        "toolchain": dict(toolchain),
        "allocator_specs": {name: ALLOCATOR_SPECS[name].to_dict() for name in ALLOCATORS},
        "targets": {},
        "notes": [],
    }


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Compare system vs candidate global allocators across Linux glibc/musl builds."
    )
    parser.add_argument(
        "--binary",
        action="append",
        default=[],
        help="Binary spec [LIBC[/ARCH]:]ALLOCATOR=PATH (repeatable). Measured via tools/bash_compare.py.",
    )
    parser.add_argument(
        "--report-json",
        action="append",
        default=[],
        help="Pre-recorded bash_compare JSON spec [LIBC[/ARCH]:]ALLOCATOR=PATH (repeatable).",
    )
    parser.add_argument(
        "--libc",
        action="append",
        default=[],
        help="Target libc for matrix/dry-run (glibc, musl). Defaults to both in --dry-run.",
    )
    parser.add_argument(
        "--arch",
        action="append",
        default=[],
        help="Target arch for matrix/dry-run (x86_64, aarch64). Defaults to both in --dry-run.",
    )
    parser.add_argument(
        "--allocator",
        action="append",
        default=[],
        help=f"Allocator to include ({', '.join(ALLOCATORS)}). Defaults to all.",
    )
    parser.add_argument(
        "--scenario",
        action="append",
        default=[],
        help="Scenario key from tools/bash_compare.py (repeatable). Defaults to the standard 10-scenario suite.",
    )
    parser.add_argument("--manifest-dir", type=Path, default=None, help="Passed through to tools/bash_compare.py.")
    parser.add_argument("--runs", type=int, default=DEFAULT_RUNS, help=f"Measured runs per scenario (default: {DEFAULT_RUNS}).")
    parser.add_argument("--warmup", type=int, default=DEFAULT_WARMUP, help=f"Warmup runs per scenario (default: {DEFAULT_WARMUP}).")
    parser.add_argument(
        "--max-runtime-seconds",
        type=float,
        default=DEFAULT_MAX_RUNTIME_SECONDS,
        help="Per-binary bash_compare runtime cap in seconds (> 0, <= 300).",
    )
    parser.add_argument("--bash", default=None, help="Explicit bash binary passed to tools/bash_compare.py.")
    parser.add_argument("--dash", default=None, help="Explicit dash binary passed to tools/bash_compare.py.")
    parser.add_argument(
        "--instructions-backend",
        choices=("auto", "perf", "cachegrind", "none"),
        default="auto",
        help="Instruction counter backend passed to tools/bash_compare.py.",
    )
    parser.add_argument("--source-revision", default=None, help="Override source_revision metadata in bash_compare.")
    parser.add_argument(
        "--work-dir",
        type=Path,
        default=Path("target/allocator-trial"),
        help="Directory where intermediate bash_compare JSON files are written.",
    )
    parser.add_argument(
        "--cargo-lock",
        type=Path,
        default=DEFAULT_CARGO_LOCK,
        help="Path to Cargo.lock for offline locked-status reporting.",
    )
    parser.add_argument(
        "--min-speedup-pct",
        type=float,
        default=DEFAULT_MIN_SPEEDUP_PCT,
        help=f"Minimum geomean wall-time speedup %% required to adopt a candidate (default: {DEFAULT_MIN_SPEEDUP_PCT}).",
    )
    parser.add_argument(
        "--max-startup-rss-growth-pct",
        type=float,
        default=DEFAULT_MAX_STARTUP_RSS_GROWTH_PCT,
        help=f"Maximum allowed startup RSS growth %% (default: {DEFAULT_MAX_STARTUP_RSS_GROWTH_PCT}).",
    )
    parser.add_argument(
        "--max-peak-rss-growth-pct",
        type=float,
        default=DEFAULT_MAX_PEAK_RSS_GROWTH_PCT,
        help=f"Maximum allowed peak RSS growth %% (default: {DEFAULT_MAX_PEAK_RSS_GROWTH_PCT}).",
    )
    parser.add_argument(
        "--max-size-growth-pct",
        type=float,
        default=DEFAULT_MAX_SIZE_GROWTH_PCT,
        help=f"Maximum allowed binary size growth %% (default: {DEFAULT_MAX_SIZE_GROWTH_PCT}).",
    )
    parser.add_argument(
        "--max-scenario-regression-pct",
        type=float,
        default=DEFAULT_MAX_SCENARIO_REGRESSION_PCT,
        help=f"Maximum allowed single-scenario wall-time regression %% (default: {DEFAULT_MAX_SCENARIO_REGRESSION_PCT}).",
    )
    parser.add_argument(
        "--no-scenario-regression-gate",
        action="store_true",
        help="Disable the per-scenario regression gate.",
    )
    parser.add_argument(
        "--require-rss",
        action="store_true",
        help="Fail RSS budget gates if GNU time RSS measurements are unavailable.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Validate configuration, inspect Cargo.lock and toolchain, and emit the plan without running binaries.",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Exit non-zero on missing baselines/artifacts, failed runs, or unmet integrity requirements.",
    )
    parser.add_argument(
        "--require-adopt",
        action="store_true",
        help="Exit non-zero unless at least one candidate allocator passes every acceptance gate.",
    )
    parser.add_argument(
        "--allow-missing",
        action="store_true",
        help="Emit a skipped report and exit 0 when no artifacts are supplied or requested files are missing.",
    )
    parser.add_argument("--json-out", type=Path, default=None, help="Write structured JSON report to PATH.")
    parser.add_argument(
        "--markdown-out",
        "--summary-out",
        dest="markdown_out",
        type=Path,
        default=None,
        help="Write Markdown comparison tables to PATH (e.g. $GITHUB_STEP_SUMMARY).",
    )
    parser.add_argument(
        "--format",
        choices=("markdown", "json"),
        default="markdown",
        help="Stdout report format (default: markdown).",
    )
    return parser


def _validate_budgets(args: argparse.Namespace) -> GateBudgets:
    if args.min_speedup_pct < 0.0:
        raise ValueError("--min-speedup-pct must be >= 0")
    if args.max_startup_rss_growth_pct < 0.0:
        raise ValueError("--max-startup-rss-growth-pct must be >= 0")
    if args.max_peak_rss_growth_pct < 0.0:
        raise ValueError("--max-peak-rss-growth-pct must be >= 0")
    if args.max_size_growth_pct < 0.0:
        raise ValueError("--max-size-growth-pct must be >= 0")
    max_reg: float | None = None
    if not args.no_scenario_regression_gate:
        if args.max_scenario_regression_pct < 0.0:
            raise ValueError("--max-scenario-regression-pct must be >= 0")
        max_reg = float(args.max_scenario_regression_pct)
    return GateBudgets(
        min_speedup_pct=float(args.min_speedup_pct),
        max_startup_rss_growth_pct=float(args.max_startup_rss_growth_pct),
        max_peak_rss_growth_pct=float(args.max_peak_rss_growth_pct),
        max_size_growth_pct=float(args.max_size_growth_pct),
        max_scenario_regression_pct=max_reg,
        require_rss=bool(args.require_rss),
    )


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: RunnerFn = _default_subprocess_runner,
) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)

    if args.runs < 1 or args.warmup < 0:
        print("error: --runs must be >= 1 and --warmup must be >= 0", file=sys.stderr)
        return 2
    if args.max_runtime_seconds <= 0.0 or args.max_runtime_seconds > 300.0:
        print("error: --max-runtime-seconds must be > 0 and <= 300", file=sys.stderr)
        return 2

    try:
        budgets = _validate_budgets(args)
        libcs = [validate_libc(x) for x in args.libc] if args.libc else list(LIBC_TARGETS)
        arches = [normalize_arch(x) for x in args.arch] if args.arch else list(ARCHES)
        allocators = [validate_allocator(x) for x in args.allocator] if args.allocator else list(ALLOCATORS)
        default_libc = libcs[0] if len(args.libc) == 1 else "glibc"
        default_arch = arches[0] if len(args.arch) == 1 else default_host_arch()
        binary_specs = [
            parse_artifact_spec(raw, default_libc=default_libc, default_arch=default_arch)
            for raw in args.binary
        ]
        json_specs = [
            parse_artifact_spec(raw, default_libc=default_libc, default_arch=default_arch)
            for raw in args.report_json
        ]
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    scenarios = tuple(args.scenario) if args.scenario else DEFAULT_SCENARIOS
    known_scenarios = load_known_scenarios()
    unknown_scenarios = sorted(set(scenarios) - set(known_scenarios))
    if unknown_scenarios:
        print(
            f"error: unknown bash_compare scenario(s): {', '.join(unknown_scenarios)}",
            file=sys.stderr,
        )
        return 2

    lock_status = check_cargo_lock_status(args.cargo_lock)
    toolchain = detect_toolchain()

    if args.dry_run:
        matrix = build_matrix(libcs, arches, allocators)
        planned_commands: list[str] = []
        if binary_specs:
            for spec in binary_specs:
                out_json = args.work_dir / f"{spec.target}-{spec.allocator}.json"
                cmd = bash_compare_command(
                    spec.path,
                    json_out=out_json,
                    scenarios=scenarios,
                    manifest_dir=args.manifest_dir,
                    runs=args.runs,
                    warmup=args.warmup,
                    max_runtime_seconds=args.max_runtime_seconds,
                    bash=args.bash,
                    dash=args.dash,
                    instructions_backend=args.instructions_backend,
                    source_revision=args.source_revision,
                )
                planned_commands.append(" ".join(shlex.quote(part) for part in cmd))
        else:
            for row in matrix:
                sample_bin = Path(f"target/{row['target']}/execute-{row['allocator']}")
                out_json = args.work_dir / f"{row['target']}-{row['allocator']}.json"
                cmd = bash_compare_command(
                    sample_bin,
                    json_out=out_json,
                    scenarios=scenarios,
                    manifest_dir=args.manifest_dir,
                    runs=args.runs,
                    warmup=args.warmup,
                    max_runtime_seconds=args.max_runtime_seconds,
                    bash=args.bash,
                    dash=args.dash,
                    instructions_backend=args.instructions_backend,
                    source_revision=args.source_revision,
                )
                planned_commands.append(" ".join(shlex.quote(part) for part in cmd))

        report = _base_report(
            status="dry-run",
            decision="keep-system",
            budgets=budgets,
            scenarios=scenarios,
            runs=args.runs,
            warmup=args.warmup,
            cargo_lock_status=lock_status,
            toolchain=toolchain,
        )
        report["matrix"] = matrix
        report["planned_commands"] = planned_commands
        report["notes"].append(
            "Dry run completed; no binaries were built or executed and no network access was attempted."
        )
        if not lock_status["offline_locked_ready"]:
            report["notes"].append(
                "External allocator crates require an online Cargo.lock update (or vendored source) "
                "before non-system binaries can be built."
            )
        _write_outputs(
            report,
            json_out=args.json_out,
            markdown_out=args.markdown_out,
            stdout_format=args.format,
        )
        if args.require_adopt:
            return 1
        return 0

    if not binary_specs and not json_specs:
        report = _base_report(
            status="skipped" if args.allow_missing else "failed",
            decision="keep-system",
            budgets=budgets,
            scenarios=scenarios,
            runs=args.runs,
            warmup=args.warmup,
            cargo_lock_status=lock_status,
            toolchain=toolchain,
        )
        report["notes"].append(
            "No --binary or --report-json inputs were supplied. Pass --dry-run to inspect the trial matrix."
        )
        _write_outputs(
            report,
            json_out=args.json_out,
            markdown_out=args.markdown_out,
            stdout_format=args.format,
        )
        return 0 if args.allow_missing else 1

    # Detect duplicate (target, allocator) entries across inputs.
    seen_slots: set[tuple[str, str]] = set()
    for spec in (*binary_specs, *json_specs):
        slot = (spec.target, spec.allocator)
        if slot in seen_slots:
            print(
                f"error: duplicate input for target {spec.target!r} allocator {spec.allocator!r}",
                file=sys.stderr,
            )
            return 2
        seen_slots.add(slot)

    missing_files = [
        f"{spec.target}:{spec.allocator} ({spec.path})"
        for spec in (*binary_specs, *json_specs)
        if not spec.path.is_file()
    ]
    if missing_files:
        report = _base_report(
            status="skipped" if args.allow_missing else "failed",
            decision="keep-system",
            budgets=budgets,
            scenarios=scenarios,
            runs=args.runs,
            warmup=args.warmup,
            cargo_lock_status=lock_status,
            toolchain=toolchain,
        )
        report["notes"].append("Missing input file(s): " + ", ".join(missing_files))
        _write_outputs(
            report,
            json_out=args.json_out,
            markdown_out=args.markdown_out,
            stdout_format=args.format,
        )
        return 0 if args.allow_missing else 1

    metrics_by_target: dict[str, dict[str, dict[str, Any]]] = {}
    target_coords: dict[str, tuple[str, str]] = {}
    errors: list[str] = []

    for spec in binary_specs:
        args.work_dir.mkdir(parents=True, exist_ok=True)
        out_json = args.work_dir / f"{spec.target}-{spec.allocator}.json"
        cmd = bash_compare_command(
            spec.path,
            json_out=out_json,
            scenarios=scenarios,
            manifest_dir=args.manifest_dir,
            runs=args.runs,
            warmup=args.warmup,
            max_runtime_seconds=args.max_runtime_seconds,
            bash=args.bash,
            dash=args.dash,
            instructions_backend=args.instructions_backend,
            source_revision=args.source_revision,
        )
        rc = runner(cmd)
        if rc != 0:
            errors.append(f"bash_compare failed (exit {rc}) for {spec.target}:{spec.allocator}")
            continue
        if not out_json.is_file():
            errors.append(f"bash_compare did not write {out_json} for {spec.target}:{spec.allocator}")
            continue
        try:
            payload = json.loads(out_json.read_text(encoding="utf-8"))
            metrics = extract_metrics(payload, binary_path=spec.path)
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            errors.append(f"invalid report for {spec.target}:{spec.allocator}: {exc}")
            continue
        metrics_by_target.setdefault(spec.target, {})[spec.allocator] = metrics
        target_coords[spec.target] = (spec.libc, spec.arch)

    for spec in json_specs:
        try:
            payload = json.loads(spec.path.read_text(encoding="utf-8"))
            metrics = extract_metrics(payload)
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            errors.append(f"invalid report {spec.path} for {spec.target}:{spec.allocator}: {exc}")
            continue
        metrics_by_target.setdefault(spec.target, {})[spec.allocator] = metrics
        target_coords[spec.target] = (spec.libc, spec.arch)

    targets_out: dict[str, Any] = {}
    integrity_errors: list[str] = list(errors)
    any_adopt = False
    rss_missing_any = False

    for target in sorted(metrics_by_target.keys()):
        libc, arch = target_coords[target]
        alloc_map = metrics_by_target[target]
        if "system" not in alloc_map:
            integrity_errors.append(f"target {target} is missing required 'system' baseline")
            targets_out[target] = {
                "libc": libc,
                "arch": arch,
                "baseline": None,
                "comparisons": [],
                "selection": {
                    "winner": "system",
                    "decision": "keep-system",
                    "reason": "missing system baseline report",
                },
            }
            continue

        baseline = alloc_map["system"]
        comparisons: list[dict[str, Any]] = []
        for allocator in ALLOCATORS:
            if allocator == "system" or allocator not in alloc_map:
                continue
            comp = compare_allocator_to_system(
                baseline,
                alloc_map[allocator],
                allocator=allocator,
                libc=libc,
                arch=arch,
                budgets=budgets,
            )
            comparisons.append(comp)
            for check in comp["checks"]:
                if check["status"] == "missing-fail":
                    rss_missing_any = True

        selection = select_target_winner(comparisons)
        if selection["decision"] == "adopt":
            any_adopt = True
        targets_out[target] = {
            "libc": libc,
            "arch": arch,
            "baseline": baseline,
            "comparisons": comparisons,
            "selection": selection,
        }

    if integrity_errors:
        status = "failed"
    elif rss_missing_any and budgets.require_rss:
        status = "failed"
    else:
        status = "ok"

    overall_decision = "adopt" if any_adopt else "keep-system"
    report = _base_report(
        status=status,
        decision=overall_decision,
        budgets=budgets,
        scenarios=scenarios,
        runs=args.runs,
        warmup=args.warmup,
        cargo_lock_status=lock_status,
        toolchain=toolchain,
    )
    report["targets"] = targets_out
    if integrity_errors:
        report["notes"].extend(integrity_errors)
    if rss_missing_any and budgets.require_rss:
        report["notes"].append("One or more required RSS measurements were unavailable.")

    _write_outputs(
        report,
        json_out=args.json_out,
        markdown_out=args.markdown_out,
        stdout_format=args.format,
    )
    if status == "failed" and (args.check or bool(integrity_errors) or rss_missing_any):
        return 1
    if args.require_adopt and not any_adopt:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
