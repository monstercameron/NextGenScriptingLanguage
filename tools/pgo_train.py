#!/usr/bin/env python3
"""Reproducible Linux PGO training, merge, rebuild, and comparison driver.

Companion to tools/bash_compare.py, tools/compare_latency.py, and
tools/bolt_profile.py for GitHub issue #288 ("Perf (codegen): Train release
codegen on representative interpreter workloads").

Pipeline stages:
  1. Build and measure the unmodified release baseline (`size -A`,
     `tools/bash_compare.py`, optional `perf stat` counters).
  2. Build an LLVM-instrumented release binary with `-Cprofile-generate`.
  3. Train the instrumented binary on representative `tools/bash_compare.py`
     scenarios covering startup, builtin loop, spawn loop, text, JSON, and
     pipe workloads, plus `examples/*.program` checks and a JSON stdin sample.
  4. Verify `*.profraw` files were emitted and merge them via
     `llvm-profdata merge -o <profdata> <profraw_dir>`.
  5. Rebuild with `-Cprofile-use=<profdata>` (and
     `-Cllvm-args=-pgo-warn-missing-function` by default).
  6. Verify parity (`--version`, noop run, `examples/*.program` checks, JSON
     sample stdout), measure the PGO binary (`size -A`, `bash_compare.py`,
     `compare_latency.py`, optional `perf stat`), evaluate optional gates,
     and emit structured JSON + Markdown reports.

Supports `--dry-run` (plan emission without building/executing) and `--check`
(non-zero exit when configured regression/size/speedup gates fail).

Python 3.9+, standard library only.
"""
from __future__ import annotations

import argparse
import glob
import json
import math
import os
import platform
import re
import shlex
import shutil
import stat
import statistics
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

SCHEMA_VERSION = 1

DEFAULT_BIN = "execute"
DEFAULT_OUTPUT_DIR = Path("target")
DEFAULT_MANIFEST_DIR = Path("manifests")
DEFAULT_EXAMPLES_DIR = Path("examples")
DEFAULT_BASELINE_LABEL = "baseline"
DEFAULT_CANDIDATE_LABEL = "pgo"

DEFAULT_TRAINING_RUNS = 5
DEFAULT_COMPARE_RUNS = 7
DEFAULT_WARMUP = 1
DEFAULT_PERF_REPEAT = 3

DEFAULT_MIN_SPEEDUP_PCT = 5.0
DEFAULT_MAX_SIZE_GROWTH_PCT = 10.0
DEFAULT_MAX_SCENARIO_REGRESSION_PCT = 5.0

# Representative interpreter workloads covering all 6 issue #288 categories:
# startup, builtin loop, spawn loop, text, JSON, pipe.
DEFAULT_TRAINING_SCENARIOS: tuple[str, ...] = (
    "startup",
    "builtin_loop",
    "spawn_loop",
    "text_upper",
    "json_get",
    "pipeline_5",
)
DEFAULT_COMPARE_SCENARIOS: tuple[str, ...] = DEFAULT_TRAINING_SCENARIOS

SCENARIO_CATEGORIES: dict[str, tuple[str, ...]] = {
    "startup": ("startup", "checkpoint_resume"),
    "builtin_loop": ("builtin_loop", "arithmetic_loop"),
    "spawn_loop": ("spawn_loop", "one_external", "command_substitution_loop"),
    "text": (
        "text_upper",
        "text_replace",
        "read_10k_lines",
        "suffix_strip",
        "text_substitution",
        "here_string",
        "grep_cut_sort_uniq",
    ),
    "json": ("json_get", "json_filter_map", "jsonl_parse", "csv_parse"),
    "pipe": ("pipeline_5", "pipe_100mb", "find_xargs", "capture_1mb"),
}

# Synced with tools/bash_compare.py SCENARIOS.
KNOWN_SCENARIOS: frozenset[str] = frozenset(
    {
        "startup",
        "one_external",
        "pipeline_5",
        "builtin_loop",
        "spawn_loop",
        "text_upper",
        "json_get",
        "pipe_100mb",
        "read_10k_lines",
        "grep_cut_sort_uniq",
        "glob_1000",
        "file_tests_1000",
        "suffix_strip",
        "here_string",
        "command_substitution_loop",
        "find_xargs",
        "capture_1mb",
        "csv_parse",
        "environment",
        "text_substitution",
        "checkpoint_resume",
        "write_small_files",
        "text_replace",
        "json_filter_map",
        "jsonl_parse",
        "arithmetic_loop",
    }
)

DEFAULT_PERF_EVENTS: tuple[str, ...] = (
    "page-faults",
    "instructions:u",
    "icache-misses",
    "branch-misses",
)

DEFAULT_JSON_SAMPLE = '{"sample":{"name":"profile","items":[1,2,3]}}\n'
DEFAULT_JSON_SAMPLE_PROGRAM = "json-compact.program"
DEFAULT_NOOP_PROGRAM = 'use value ""\n'

REQUIRED_TOOLS: tuple[str, ...] = ("cargo", "llvm-profdata")
ALL_TOOLS: tuple[str, ...] = ("cargo", "rustc", "llvm-profdata", "size", "perf")
DEFAULT_EXTRA_BIN_PATTERNS: tuple[str, ...] = ("/usr/lib/llvm-*/bin",)

REPO_ROOT = Path(__file__).resolve().parents[1]
BASH_COMPARE_SCRIPT = REPO_ROOT / "tools" / "bash_compare.py"
COMPARE_LATENCY_SCRIPT = REPO_ROOT / "tools" / "compare_latency.py"

CommandRunner = Callable[..., subprocess.CompletedProcess[str]]
ToolDetector = Callable[..., dict[str, str | None]]


@dataclass(frozen=True)
class PgoPaths:
    output_dir: Path
    profraw_dir: Path
    profdata_path: Path
    manifest_dir: Path
    examples_dir: Path
    release_binary: Path
    baseline_binary: Path
    instrumented_binary: Path
    pgo_binary: Path
    baseline_json: Path
    training_json: Path
    trained_json: Path
    paired_json: Path

    def as_dict(self) -> dict[str, str]:
        return {
            "output_dir": str(self.output_dir),
            "profraw_dir": str(self.profraw_dir),
            "profdata_path": str(self.profdata_path),
            "manifest_dir": str(self.manifest_dir),
            "examples_dir": str(self.examples_dir),
            "release_binary": str(self.release_binary),
            "baseline_binary": str(self.baseline_binary),
            "instrumented_binary": str(self.instrumented_binary),
            "pgo_binary": str(self.pgo_binary),
            "baseline_json": str(self.baseline_json),
            "training_json": str(self.training_json),
            "trained_json": str(self.trained_json),
            "paired_json": str(self.paired_json),
        }


def resolve_paths(
    output_dir: Path = DEFAULT_OUTPUT_DIR,
    *,
    profraw_dir: Path | None = None,
    profdata_path: Path | None = None,
    manifest_dir: Path = DEFAULT_MANIFEST_DIR,
    examples_dir: Path = DEFAULT_EXAMPLES_DIR,
    bin_name: str = DEFAULT_BIN,
    target: str | None = None,
) -> PgoPaths:
    out = output_dir.resolve()
    raw_dir = (profraw_dir if profraw_dir is not None else out / "pgo-data").resolve()
    profdata = (
        profdata_path if profdata_path is not None else out / f"{bin_name}.profdata"
    ).resolve()
    release_dir = (
        out / target / "release" if target else out / "release"
    )
    release_bin = release_dir / bin_name
    return PgoPaths(
        output_dir=out,
        profraw_dir=raw_dir,
        profdata_path=profdata,
        manifest_dir=manifest_dir.resolve(),
        examples_dir=examples_dir.resolve(),
        release_binary=release_bin,
        baseline_binary=out / f"{bin_name}-pgo-baseline",
        instrumented_binary=out / f"{bin_name}-pgo-instrumented",
        pgo_binary=out / f"{bin_name}-pgo",
        baseline_json=out / "pgo-baseline.json",
        training_json=out / "pgo-training.json",
        trained_json=out / "pgo-trained.json",
        paired_json=out / "pgo-paired-latency.json",
    )


def _llvm_extra_dirs(extra_dirs: Sequence[str | Path] | None = None) -> list[str]:
    if extra_dirs is not None:
        return [str(d) for d in extra_dirs]
    dirs: list[str] = []
    for pattern in DEFAULT_EXTRA_BIN_PATTERNS:
        dirs.extend(sorted(glob.glob(pattern), reverse=True))
    return dirs


def detect_tools(
    required: Sequence[str] = ALL_TOOLS,
    *,
    path_env: str | None = None,
    extra_dirs: Sequence[str | Path] | None = None,
) -> dict[str, str | None]:
    """Locate cargo, rustc, llvm-profdata, size, and perf."""
    search_parts: list[str] = []
    effective_path = os.environ.get("PATH", "") if path_env is None else path_env
    if effective_path:
        search_parts.append(effective_path)
    if path_env is None or extra_dirs is not None:
        search_parts.extend(_llvm_extra_dirs(extra_dirs))
    search_path = os.pathsep.join(search_parts) if search_parts else ""
    found: dict[str, str | None] = {
        tool: (shutil.which(tool, path=search_path) if search_path else None)
        for tool in required
    }

    # On rustup installations, llvm-profdata may live in the rustc sysroot
    # (via `rustup component add llvm-tools`) rather than on PATH.
    if (
        path_env is None
        and "llvm-profdata" in found
        and found["llvm-profdata"] is None
    ):
        rustc = found.get("rustc") or shutil.which("rustc", path=search_path or None)
        if rustc:
            try:
                proc = subprocess.run(
                    [rustc, "--print", "target-libdir"],
                    capture_output=True,
                    text=True,
                    check=False,
                )
            except OSError:
                proc = None
            if proc is not None and proc.returncode == 0:
                target_libdir = proc.stdout.strip()
                if target_libdir:
                    rustup_bin = Path(target_libdir).parent / "bin"
                    candidate = shutil.which("llvm-profdata", path=str(rustup_bin))
                    if candidate:
                        found["llvm-profdata"] = candidate
    return found


def missing_required_tools(tools: Mapping[str, str | None]) -> list[str]:
    """Return sorted list of required PGO tools that are missing."""
    return sorted(name for name in REQUIRED_TOOLS if not tools.get(name))


def select_training_scenarios(
    scenarios: Sequence[str] | None = None,
    *,
    categories: Sequence[str] | None = None,
    known: frozenset[str] = KNOWN_SCENARIOS,
) -> list[str]:
    """Select and validate deduplicated training scenario keys."""
    if not scenarios and not categories:
        return list(DEFAULT_TRAINING_SCENARIOS)

    selected: list[str] = []
    seen: set[str] = set()

    def add(key: str) -> None:
        normalized = key.strip()
        if not normalized:
            raise ValueError("scenario key must not be empty")
        if known and normalized not in known:
            raise ValueError(
                f"unknown bash_compare scenario {normalized!r}; "
                f"known scenarios: {', '.join(sorted(known))}"
            )
        if normalized not in seen:
            seen.add(normalized)
            selected.append(normalized)

    if categories:
        for cat in categories:
            cat_key = cat.strip().lower()
            if cat_key not in SCENARIO_CATEGORIES:
                raise ValueError(
                    f"unknown workload category {cat!r}; "
                    f"choose from {', '.join(sorted(SCENARIO_CATEGORIES))}"
                )
            for scenario in SCENARIO_CATEGORIES[cat_key]:
                add(scenario)

    if scenarios:
        for scenario in scenarios:
            add(scenario)

    if not selected:
        raise ValueError("at least one training scenario must be selected")
    return selected


def merge_rustflags(*parts: str | None) -> str:
    """Join non-empty RUSTFLAGS fragments with single spaces."""
    return " ".join(part.strip() for part in parts if part and part.strip())


def build_profile_generate_flag(profraw_dir: str | Path) -> str:
    """Return the rustc `-Cprofile-generate=<dir>` flag."""
    return f"-Cprofile-generate={Path(profraw_dir).resolve()}"


def build_profile_use_flag(profdata_path: str | Path) -> str:
    """Return the rustc `-Cprofile-use=<profdata>` flag."""
    return f"-Cprofile-use={Path(profdata_path).resolve()}"


def build_pgo_generate_rustflags(
    profraw_dir: str | Path,
    *,
    profile_generate_flag: str | None = None,
    extra_rustflags: str | None = None,
) -> str:
    flag = profile_generate_flag or build_profile_generate_flag(profraw_dir)
    if "-Cprofile-generate=" not in flag:
        raise ValueError(
            f"profile-generate flag must contain '-Cprofile-generate=', got {flag!r}"
        )
    return merge_rustflags(flag, extra_rustflags)


def build_pgo_use_rustflags(
    profdata_path: str | Path,
    *,
    profile_use_flag: str | None = None,
    warn_missing_function: bool = True,
    extra_rustflags: str | None = None,
) -> str:
    flag = profile_use_flag or build_profile_use_flag(profdata_path)
    if "-Cprofile-use=" not in flag:
        raise ValueError(
            f"profile-use flag must contain '-Cprofile-use=', got {flag!r}"
        )
    warn_flag = (
        "-Cllvm-args=-pgo-warn-missing-function"
        if warn_missing_function and "pgo-warn-missing-function" not in flag
        else None
    )
    return merge_rustflags(flag, warn_flag, extra_rustflags)


def build_cargo_command(
    bin_name: str = DEFAULT_BIN,
    *,
    cargo_binary: str = "cargo",
    locked: bool = True,
    target: str | None = None,
    features: str | None = None,
) -> list[str]:
    """Construct a release `cargo build` command."""
    cmd = [cargo_binary, "build"]
    if locked:
        cmd.append("--locked")
    cmd.extend(["--release", "--bin", bin_name])
    if target:
        cmd.extend(["--target", target])
    if features:
        cmd.extend(["--features", features])
    return cmd


def build_profdata_merge_command(
    profraw_inputs: Sequence[str | Path],
    output_profdata: str | Path,
    *,
    llvm_profdata_binary: str = "llvm-profdata",
    sparse: bool = False,
) -> list[str]:
    """Construct an `llvm-profdata merge` command."""
    inputs = [str(p) for p in profraw_inputs]
    if not inputs:
        raise ValueError("llvm-profdata merge requires at least one profraw input or directory")
    cmd = [llvm_profdata_binary, "merge"]
    if sparse:
        cmd.append("-sparse")
    cmd.extend(["-o", str(output_profdata), *inputs])
    return cmd


def build_bash_compare_command(
    binary: str | Path,
    *,
    manifest_dir: str | Path,
    runs: int,
    warmup: int,
    scenarios: Sequence[str],
    json_out: str | Path,
    python_binary: str | None = None,
    bash_compare_script: str | Path | None = None,
) -> list[str]:
    """Construct a `tools/bash_compare.py` invocation for the selected scenarios."""
    if runs < 1 or warmup < 0:
        raise ValueError("runs must be >= 1 and warmup must be >= 0")
    if not scenarios:
        raise ValueError("at least one scenario is required")
    py = python_binary or sys.executable
    script = str(bash_compare_script or BASH_COMPARE_SCRIPT)
    cmd = [
        py,
        script,
        str(binary),
        "--manifest-dir",
        str(manifest_dir),
        "--runs",
        str(runs),
        "--warmup",
        str(warmup),
    ]
    for scenario in scenarios:
        cmd.extend(["--only", scenario])
    cmd.extend(["--json-out", str(json_out)])
    return cmd


def build_compare_latency_command(
    baseline_binary: str | Path,
    candidate_binary: str | Path,
    *,
    baseline_label: str,
    candidate_label: str,
    manifest_dir: str | Path,
    runs: int,
    warmup: int,
    json_out: str | Path,
    python_binary: str | None = None,
    compare_latency_script: str | Path | None = None,
) -> list[str]:
    """Construct a `tools/compare_latency.py` paired latency invocation."""
    if runs < 1 or warmup < 0:
        raise ValueError("runs must be >= 1 and warmup must be >= 0")
    py = python_binary or sys.executable
    script = str(compare_latency_script or COMPARE_LATENCY_SCRIPT)
    return [
        py,
        script,
        "--baseline",
        str(baseline_binary),
        "--candidate",
        str(candidate_binary),
        "--baseline-label",
        baseline_label,
        "--candidate-label",
        candidate_label,
        "--manifest-dir",
        str(manifest_dir),
        "--runs",
        str(runs),
        "--warmup",
        str(warmup),
        "--json-out",
        str(json_out),
    ]


def build_perf_stat_command(
    perf_binary: str,
    command: Sequence[str],
    *,
    events: Sequence[str] = DEFAULT_PERF_EVENTS,
    repeat: int = 1,
) -> list[str]:
    """Construct a CSV `perf stat -x,` command."""
    if not events:
        raise ValueError("at least one perf event is required")
    if repeat < 1:
        raise ValueError("perf repeat must be >= 1")
    cmd = [perf_binary, "stat", "-x,", "-e", ",".join(events)]
    if repeat > 1:
        cmd.extend(["-r", str(repeat)])
    cmd.extend(["--", *command])
    return cmd


def build_execution_plan(
    paths: PgoPaths,
    *,
    tools: Mapping[str, str | None],
    training_scenarios: Sequence[str],
    compare_scenarios: Sequence[str],
    training_runs: int = DEFAULT_TRAINING_RUNS,
    compare_runs: int = DEFAULT_COMPARE_RUNS,
    warmup: int = DEFAULT_WARMUP,
    bin_name: str = DEFAULT_BIN,
    locked: bool = True,
    target: str | None = None,
    features: str | None = None,
    extra_rustflags: str | None = None,
    profile_generate_flag: str | None = None,
    profile_use_flag: str | None = None,
    warn_missing_function: bool = True,
    sparse_merge: bool = False,
    check_examples: bool = True,
    run_json_sample: bool = True,
    paired_latency: bool = True,
    collect_perf: bool = True,
    perf_events: Sequence[str] = DEFAULT_PERF_EVENTS,
    perf_repeat: int = DEFAULT_PERF_REPEAT,
    baseline_label: str = DEFAULT_BASELINE_LABEL,
    candidate_label: str = DEFAULT_CANDIDATE_LABEL,
    min_speedup_pct: float | None = DEFAULT_MIN_SPEEDUP_PCT,
    max_size_growth_pct: float | None = DEFAULT_MAX_SIZE_GROWTH_PCT,
    max_scenario_regression_pct: float | None = None,
) -> dict[str, Any]:
    """Build the ordered, deterministic PGO command plan."""
    cargo_bin = tools.get("cargo") or "cargo"
    profdata_bin = tools.get("llvm-profdata") or "llvm-profdata"
    size_bin = tools.get("size") or "size"
    perf_bin = tools.get("perf") or "perf"

    gen_flags = build_pgo_generate_rustflags(
        paths.profraw_dir,
        profile_generate_flag=profile_generate_flag,
        extra_rustflags=extra_rustflags,
    )
    use_flags = build_pgo_use_rustflags(
        paths.profdata_path,
        profile_use_flag=profile_use_flag,
        warn_missing_function=warn_missing_function,
        extra_rustflags=extra_rustflags,
    )
    profile_file_pattern = str(paths.profraw_dir / f"{bin_name}-%p-%m.profraw")
    base_cargo = build_cargo_command(
        bin_name,
        cargo_binary=cargo_bin,
        locked=locked,
        target=target,
        features=features,
    )

    steps: list[dict[str, Any]] = [
        {
            "id": "build_baseline",
            "phase": "baseline",
            "command": base_cargo,
            "env": {"RUSTFLAGS": extra_rustflags} if extra_rustflags else {},
            "description": f"Build unmodified release binary and copy to {paths.baseline_binary}",
        },
        {
            "id": "measure_baseline_size",
            "phase": "baseline",
            "command": [size_bin, "-A", str(paths.baseline_binary)],
            "env": {},
            "description": "Record baseline binary file size and `size -A` section sizes",
        },
        {
            "id": "measure_baseline_bench",
            "phase": "baseline",
            "command": build_bash_compare_command(
                paths.baseline_binary,
                manifest_dir=paths.manifest_dir,
                runs=compare_runs,
                warmup=warmup,
                scenarios=compare_scenarios,
                json_out=paths.baseline_json,
            ),
            "env": {},
            "description": "Benchmark unmodified baseline on comparison scenarios",
        },
    ]
    if collect_perf:
        steps.append(
            {
                "id": "measure_baseline_perf",
                "phase": "baseline",
                "command": build_perf_stat_command(
                    perf_bin,
                    [str(paths.baseline_binary), "run", "<noop.program>", "--manifest-dir", str(paths.manifest_dir)],
                    events=perf_events,
                    repeat=perf_repeat,
                ),
                "env": {},
                "description": "Best-effort `perf stat` counters for baseline startup",
            }
        )

    steps.extend(
        [
            {
                "id": "build_instrumented",
                "phase": "instrument",
                "command": base_cargo,
                "env": {"RUSTFLAGS": gen_flags},
                "description": "Build LLVM-instrumented release binary with -Cprofile-generate",
            },
            {
                "id": "train_bash_compare",
                "phase": "train",
                "command": build_bash_compare_command(
                    paths.release_binary,
                    manifest_dir=paths.manifest_dir,
                    runs=training_runs,
                    warmup=warmup,
                    scenarios=training_scenarios,
                    json_out=paths.training_json,
                ),
                "env": {"LLVM_PROFILE_FILE": profile_file_pattern},
                "description": "Train instrumented binary on representative bash_compare scenarios",
            },
        ]
    )
    if check_examples:
        steps.append(
            {
                "id": "train_examples_check",
                "phase": "train",
                "command": [str(paths.release_binary), "check", str(paths.examples_dir / "*.program")],
                "env": {"LLVM_PROFILE_FILE": profile_file_pattern},
                "description": "Exercise parser/checker paths across examples/*.program",
            }
        )
    if run_json_sample:
        steps.append(
            {
                "id": "train_json_sample",
                "phase": "train",
                "command": [
                    str(paths.release_binary),
                    "run",
                    str(paths.examples_dir / DEFAULT_JSON_SAMPLE_PROGRAM),
                ],
                "env": {"LLVM_PROFILE_FILE": profile_file_pattern},
                "description": "Exercise JSON compact pipeline with representative stdin sample",
            }
        )

    steps.extend(
        [
            {
                "id": "merge_profiles",
                "phase": "merge",
                "command": build_profdata_merge_command(
                    [paths.profraw_dir],
                    paths.profdata_path,
                    llvm_profdata_binary=profdata_bin,
                    sparse=sparse_merge,
                ),
                "env": {},
                "description": "Verify *.profraw files exist and merge via llvm-profdata merge",
            },
            {
                "id": "build_pgo",
                "phase": "rebuild",
                "command": base_cargo,
                "env": {"RUSTFLAGS": use_flags},
                "description": f"Rebuild release binary with -Cprofile-use and copy to {paths.pgo_binary}",
            },
            {
                "id": "measure_pgo_size",
                "phase": "evaluate",
                "command": [size_bin, "-A", str(paths.pgo_binary)],
                "env": {},
                "description": "Record PGO binary file size and `size -A` section sizes",
            },
            {
                "id": "measure_pgo_bench",
                "phase": "evaluate",
                "command": build_bash_compare_command(
                    paths.pgo_binary,
                    manifest_dir=paths.manifest_dir,
                    runs=compare_runs,
                    warmup=warmup,
                    scenarios=compare_scenarios,
                    json_out=paths.trained_json,
                ),
                "env": {},
                "description": "Benchmark PGO binary on comparison scenarios",
            },
        ]
    )
    if check_examples:
        steps.append(
            {
                "id": "verify_pgo_examples",
                "phase": "verify",
                "command": [str(paths.pgo_binary), "check", str(paths.examples_dir / "*.program")],
                "env": {},
                "description": "Verify PGO binary passes `check` on examples/*.program",
            }
        )
    if paired_latency:
        steps.append(
            {
                "id": "measure_paired_latency",
                "phase": "evaluate",
                "command": build_compare_latency_command(
                    paths.baseline_binary,
                    paths.pgo_binary,
                    baseline_label=baseline_label,
                    candidate_label=candidate_label,
                    manifest_dir=paths.manifest_dir,
                    runs=compare_runs,
                    warmup=warmup,
                    json_out=paths.paired_json,
                ),
                "env": {},
                "description": "Run interleaved AB/BA paired latency comparison",
            }
        )
    if collect_perf:
        steps.append(
            {
                "id": "measure_pgo_perf",
                "phase": "evaluate",
                "command": build_perf_stat_command(
                    perf_bin,
                    [str(paths.pgo_binary), "run", "<noop.program>", "--manifest-dir", str(paths.manifest_dir)],
                    events=perf_events,
                    repeat=perf_repeat,
                ),
                "env": {},
                "description": "Best-effort `perf stat` counters for PGO startup",
            }
        )

    return {
        "labels": {"baseline": baseline_label, "candidate": candidate_label},
        "paths": paths.as_dict(),
        "rustflags": {
            "baseline": extra_rustflags or "",
            "generate": gen_flags,
            "use": use_flags,
        },
        "llvm_profile_file": profile_file_pattern,
        "training_scenarios": list(training_scenarios),
        "compare_scenarios": list(compare_scenarios),
        "runs": {
            "training": training_runs,
            "compare": compare_runs,
            "warmup": warmup,
            "perf_repeat": perf_repeat,
        },
        "thresholds": {
            "min_speedup_pct": min_speedup_pct,
            "max_size_growth_pct": max_size_growth_pct,
            "max_scenario_regression_pct": max_scenario_regression_pct,
        },
        "perf_events": list(perf_events) if collect_perf else [],
        "steps": steps,
    }


def parse_size_a_text(text: str) -> dict[str, Any]:
    """Parse `size -A` output into section byte counts."""
    sections: dict[str, int] = {}
    total_bytes: int | None = None
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        total_match = re.match(r"^Total\s+(\d+)\s*$", line)
        if total_match:
            total_bytes = int(total_match.group(1))
            continue
        sec_match = re.match(r"^(\S+)\s+(\d+)\s+(?:0x[0-9a-fA-F]+|\d+)\s*$", line)
        if sec_match:
            name = sec_match.group(1)
            size = int(sec_match.group(2))
            if name.lower() == "section":
                continue
            sections[name] = size
    if total_bytes is None and sections:
        total_bytes = sum(sections.values())
    return {
        "text_bytes": sections.get(".text"),
        "rodata_bytes": sections.get(".rodata"),
        "data_bytes": sections.get(".data"),
        "bss_bytes": sections.get(".bss"),
        "total_bytes": total_bytes,
        "sections": sections,
    }


def read_section_sizes(
    binary: str | Path,
    *,
    size_binary: str | None = None,
) -> dict[str, Any] | None:
    """Run `size -A` on binary if available, returning parsed section sizes."""
    tool = size_binary or shutil.which("size")
    if not tool:
        return None
    try:
        result = subprocess.run(
            [tool, "-A", str(binary)],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return None
    if result.returncode != 0:
        return None
    parsed = parse_size_a_text(result.stdout)
    return parsed if parsed["sections"] or parsed["total_bytes"] is not None else None


def parse_perf_stat_csv(text: str) -> dict[str, Any]:
    """Parse `perf stat -x,` CSV output into numeric counters.

    Unavailable counters (`<not counted>`, `<not supported>`) are recorded as
    None and listed in `unavailable_events` instead of being coerced to zero.
    """
    counters: dict[str, int | float | None] = {}
    units: dict[str, str] = {}
    unavailable: list[str] = []
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        parts = [part.strip() for part in line.split(",")]
        if len(parts) < 3:
            continue
        raw_val, unit, event = parts[0], parts[1], parts[2]
        if not event:
            continue
        if raw_val.startswith("<") or raw_val == "":
            counters[event] = None
            unavailable.append(event)
            continue
        cleaned = raw_val.replace("_", "").replace(" ", "")
        try:
            value: int | float = int(cleaned)
        except ValueError:
            try:
                value = float(cleaned)
            except ValueError:
                counters[event] = None
                unavailable.append(event)
                continue
        counters[event] = value
        if unit:
            units[event] = unit
    return {
        "status": "ok" if any(v is not None for v in counters.values()) else "unavailable",
        "counters": counters,
        "units": units,
        "unavailable_events": unavailable,
    }


def collect_perf_stat(
    perf_binary: str | None,
    binary: str | Path,
    manifest_dir: str | Path,
    *,
    events: Sequence[str] = DEFAULT_PERF_EVENTS,
    repeat: int = DEFAULT_PERF_REPEAT,
) -> dict[str, Any]:
    """Best-effort `perf stat` collection on a noop startup invocation."""
    if not perf_binary:
        return {"status": "unavailable", "reason": "perf binary not found", "counters": {}}
    with tempfile.TemporaryDirectory(prefix="pgo-perf-stat-") as tmp:
        program = Path(tmp) / "startup.program"
        program.write_text(DEFAULT_NOOP_PROGRAM, encoding="utf-8")
        cmd = build_perf_stat_command(
            perf_binary,
            [str(binary), "run", str(program), "--manifest-dir", str(manifest_dir)],
            events=events,
            repeat=repeat,
        )
        try:
            result = subprocess.run(cmd, capture_output=True, text=True, check=False)
        except OSError as exc:
            return {"status": "unavailable", "reason": str(exc), "counters": {}}
        if result.returncode != 0:
            return {
                "status": "unavailable",
                "reason": (result.stderr.strip() or f"perf exited {result.returncode}")[:400],
                "counters": {},
            }
        raw_output = result.stderr if result.stderr.strip() else result.stdout
        parsed = parse_perf_stat_csv(raw_output)
        return parsed


def extract_bash_compare_report(
    data: Mapping[str, Any],
) -> tuple[dict[str, float], int | None, dict[str, int | float | None]]:
    """Extract {scenario: median_ms}, binary byte size, and instruction counts."""
    latencies: dict[str, float] = {}
    instructions: dict[str, int | float | None] = {}
    results = data.get("results")
    if isinstance(results, list):
        for row in results:
            if not isinstance(row, Mapping):
                continue
            key = row.get("key")
            execute = row.get("execute")
            if not isinstance(key, str) or not isinstance(execute, Mapping):
                continue
            median_ms = execute.get("median_ms")
            if isinstance(median_ms, (int, float)) and not isinstance(median_ms, bool):
                latencies[key] = float(median_ms)
            med_instr = execute.get("median_instructions")
            if isinstance(med_instr, (int, float)) and not isinstance(med_instr, bool):
                instructions[key] = med_instr
            else:
                instructions[key] = None
    elif isinstance(results, Mapping):
        for key, value in results.items():
            if not isinstance(key, str) or not isinstance(value, Mapping):
                continue
            median_ms = value.get("median_ms")
            if isinstance(median_ms, (int, float)) and not isinstance(median_ms, bool):
                latencies[key] = float(median_ms)
            med_instr = value.get("median_instructions")
            if isinstance(med_instr, (int, float)) and not isinstance(med_instr, bool):
                instructions[key] = med_instr
            else:
                instructions[key] = None

    size_bytes: int | None = None
    sizes = data.get("sizes")
    if isinstance(sizes, Mapping):
        raw_size = sizes.get("execute")
        if isinstance(raw_size, int) and not isinstance(raw_size, bool) and raw_size > 0:
            size_bytes = raw_size
    return latencies, size_bytes, instructions


def extract_paired_latency_report(
    data: Mapping[str, Any],
) -> tuple[dict[str, float], dict[str, float], dict[str, float]]:
    """Extract baseline_ms, candidate_ms, and paired_delta_pct_median maps."""
    baseline: dict[str, float] = {}
    candidate: dict[str, float] = {}
    paired_deltas: dict[str, float] = {}
    results = data.get("results")
    if isinstance(results, Mapping):
        for key, entry in results.items():
            if not isinstance(key, str) or not isinstance(entry, Mapping):
                continue
            b_val = entry.get("baseline_median_ms")
            c_val = entry.get("candidate_median_ms")
            d_val = entry.get("paired_delta_pct_median")
            if isinstance(b_val, (int, float)) and not isinstance(b_val, bool):
                baseline[key] = float(b_val)
            if isinstance(c_val, (int, float)) and not isinstance(c_val, bool):
                candidate[key] = float(c_val)
            if isinstance(d_val, (int, float)) and not isinstance(d_val, bool):
                paired_deltas[key] = float(d_val)
    return baseline, candidate, paired_deltas


def compute_speedup_pct(baseline_ms: float, candidate_ms: float) -> float:
    """Return latency speedup percentage (positive = faster, negative = slower)."""
    if baseline_ms <= 0:
        raise ValueError(f"baseline latency must be positive, got {baseline_ms}")
    if candidate_ms < 0:
        raise ValueError(f"candidate latency cannot be negative, got {candidate_ms}")
    return (baseline_ms - candidate_ms) / baseline_ms * 100.0


def compare_size_sections(
    baseline_sections: Mapping[str, Any] | None,
    candidate_sections: Mapping[str, Any] | None,
) -> dict[str, Any] | None:
    """Compute per-section byte and percent deltas from parsed `size -A` dicts."""
    if baseline_sections is None and candidate_sections is None:
        return None
    fields = (
        (".text", "text_bytes"),
        (".rodata", "rodata_bytes"),
        (".data", "data_bytes"),
        (".bss", "bss_bytes"),
        ("total", "total_bytes"),
    )
    rows: dict[str, dict[str, Any]] = {}
    for label, key in fields:
        b_val = baseline_sections.get(key) if baseline_sections else None
        c_val = candidate_sections.get(key) if candidate_sections else None
        if not isinstance(b_val, int) and not isinstance(c_val, int):
            continue
        delta_bytes: int | None = None
        delta_pct: float | None = None
        if isinstance(b_val, int) and isinstance(c_val, int):
            delta_bytes = c_val - b_val
            if b_val > 0:
                delta_pct = round(delta_bytes / b_val * 100.0, 4)
        rows[label] = {
            "baseline_bytes": b_val,
            "candidate_bytes": c_val,
            "delta_bytes": delta_bytes,
            "delta_pct": delta_pct,
        }
    return rows or None


def compare_perf_counters(
    baseline_perf: Mapping[str, Any] | None,
    candidate_perf: Mapping[str, Any] | None,
) -> dict[str, Any] | None:
    """Compute per-event deltas between baseline and candidate `perf stat` dicts."""
    if not baseline_perf and not candidate_perf:
        return None
    b_counters = (baseline_perf or {}).get("counters") or {}
    c_counters = (candidate_perf or {}).get("counters") or {}
    events = sorted(set(b_counters) | set(c_counters))
    deltas: dict[str, dict[str, Any]] = {}
    for event in events:
        b_val = b_counters.get(event)
        c_val = c_counters.get(event)
        delta: float | int | None = None
        delta_pct: float | None = None
        if (
            isinstance(b_val, (int, float))
            and not isinstance(b_val, bool)
            and isinstance(c_val, (int, float))
            and not isinstance(c_val, bool)
        ):
            delta = c_val - b_val
            if b_val > 0:
                delta_pct = round(float(delta) / float(b_val) * 100.0, 4)
        deltas[event] = {
            "baseline": b_val,
            "candidate": c_val,
            "delta": delta,
            "delta_pct": delta_pct,
        }
    return {
        "baseline_status": (baseline_perf or {}).get("status", "unavailable"),
        "candidate_status": (candidate_perf or {}).get("status", "unavailable"),
        "baseline_reason": (baseline_perf or {}).get("reason"),
        "candidate_reason": (candidate_perf or {}).get("reason"),
        "events": deltas,
    }


def compare_results(
    baseline_latencies: Mapping[str, float],
    candidate_latencies: Mapping[str, float],
    baseline_size_bytes: int,
    candidate_size_bytes: int,
    *,
    paired_deltas_pct: Mapping[str, float] | None = None,
    baseline_instructions: Mapping[str, int | float | None] | None = None,
    candidate_instructions: Mapping[str, int | float | None] | None = None,
    baseline_sections: Mapping[str, Any] | None = None,
    candidate_sections: Mapping[str, Any] | None = None,
    baseline_perf: Mapping[str, Any] | None = None,
    candidate_perf: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    """Compare baseline vs PGO timings, binary size, `size -A`, and `perf stat`."""
    if baseline_size_bytes <= 0 or candidate_size_bytes <= 0:
        raise ValueError("baseline and candidate binary sizes must be positive")

    size_delta_bytes = int(candidate_size_bytes) - int(baseline_size_bytes)
    size_delta_pct = size_delta_bytes / baseline_size_bytes * 100.0

    common_keys = sorted(set(baseline_latencies) & set(candidate_latencies))
    scenario_rows: dict[str, dict[str, Any]] = {}
    effective_speedups: list[float] = []
    ratios: list[float] = []

    for key in common_keys:
        b_ms = float(baseline_latencies[key])
        c_ms = float(candidate_latencies[key])
        median_speedup = compute_speedup_pct(b_ms, c_ms)
        delta_ms = c_ms - b_ms
        delta_pct = delta_ms / b_ms * 100.0

        paired_delta: float | None = None
        paired_speedup: float | None = None
        if paired_deltas_pct and key in paired_deltas_pct:
            paired_delta = float(paired_deltas_pct[key])
            paired_speedup = -paired_delta

        effective_speedup = paired_speedup if paired_speedup is not None else median_speedup
        effective_speedups.append(effective_speedup)
        if paired_delta is not None:
            factor = 1.0 + paired_delta / 100.0
            if factor > 0:
                ratios.append(1.0 / factor)
        elif c_ms > 0:
            ratios.append(b_ms / c_ms)

        b_instr = (baseline_instructions or {}).get(key)
        c_instr = (candidate_instructions or {}).get(key)
        instr_delta_pct: float | None = None
        if (
            isinstance(b_instr, (int, float))
            and not isinstance(b_instr, bool)
            and isinstance(c_instr, (int, float))
            and not isinstance(c_instr, bool)
            and b_instr > 0
        ):
            instr_delta_pct = round((float(c_instr) - float(b_instr)) / float(b_instr) * 100.0, 4)

        scenario_rows[key] = {
            "baseline_ms": round(b_ms, 6),
            "candidate_ms": round(c_ms, 6),
            "delta_ms": round(delta_ms, 6),
            "delta_pct": round(delta_pct, 4),
            "speedup_pct": round(median_speedup, 4),
            "paired_delta_pct_median": round(paired_delta, 4) if paired_delta is not None else None,
            "paired_speedup_pct": round(paired_speedup, 4) if paired_speedup is not None else None,
            "effective_speedup_pct": round(effective_speedup, 4),
            "regression_pct": round(max(0.0, -effective_speedup), 4),
            "source": "paired" if paired_speedup is not None else "median",
            "baseline_instructions": b_instr,
            "candidate_instructions": c_instr,
            "instructions_delta_pct": instr_delta_pct,
        }

    if effective_speedups:
        median_speedup_pct: float | None = round(statistics.median(effective_speedups), 4)
        mean_speedup_pct: float | None = round(statistics.fmean(effective_speedups), 4)
        min_speedup_pct: float | None = round(min(effective_speedups), 4)
        max_speedup_pct: float | None = round(max(effective_speedups), 4)
        worst_regression_pct: float | None = round(max(0.0, -min(effective_speedups)), 4)
    else:
        median_speedup_pct = None
        mean_speedup_pct = None
        min_speedup_pct = None
        max_speedup_pct = None
        worst_regression_pct = None

    geomean_speedup_ratio: float | None = None
    if ratios and len(ratios) == len(common_keys):
        geomean_speedup_ratio = round(math.exp(statistics.fmean(math.log(r) for r in ratios)), 6)

    return {
        "latency": {
            "scenario_count": len(common_keys),
            "median_speedup_pct": median_speedup_pct,
            "mean_speedup_pct": mean_speedup_pct,
            "geomean_speedup_ratio": geomean_speedup_ratio,
            "min_speedup_pct": min_speedup_pct,
            "max_speedup_pct": max_speedup_pct,
            "worst_regression_pct": worst_regression_pct,
            "scenarios": scenario_rows,
        },
        "size": {
            "baseline_bytes": int(baseline_size_bytes),
            "candidate_bytes": int(candidate_size_bytes),
            "delta_bytes": size_delta_bytes,
            "delta_pct": round(size_delta_pct, 4),
        },
        "sections": compare_size_sections(baseline_sections, candidate_sections),
        "perf_counters": compare_perf_counters(baseline_perf, candidate_perf),
    }


def evaluate_gates(
    comparison: Mapping[str, Any],
    *,
    min_speedup_pct: float | None = None,
    max_size_growth_pct: float | None = None,
    max_scenario_regression_pct: float | None = None,
    require_profraw: bool = False,
    profraw_count: int | None = None,
) -> dict[str, Any]:
    """Evaluate speedup, size growth, per-scenario regression, and profraw gates."""
    checks: list[dict[str, Any]] = []
    failed_checks: list[str] = []
    reasons: list[str] = []

    if require_profraw:
        profraw_ok = profraw_count is not None and profraw_count > 0
        detail = (
            f"collected {profraw_count} .profraw file(s)"
            if profraw_ok
            else "no .profraw files collected"
        )
        checks.append({"name": "profraw_collected", "passed": profraw_ok, "detail": detail})
        reasons.append(detail)
        if not profraw_ok:
            failed_checks.append("profraw_collected")

    latency = comparison.get("latency") or {}
    scenario_count = int(latency.get("scenario_count") or 0)
    median_speedup = latency.get("median_speedup_pct")
    scenarios = latency.get("scenarios") or {}
    size = comparison.get("size") or {}
    size_delta_pct = size.get("delta_pct")

    if scenario_count == 0:
        msg = "no overlapping latency scenarios to evaluate"
        checks.append({"name": "scenario_overlap", "passed": False, "detail": msg})
        failed_checks.append("scenario_overlap")
        reasons.append(msg)
        return {
            "passed": False,
            "decision": "inconclusive",
            "thresholds": {
                "min_speedup_pct": min_speedup_pct,
                "max_size_growth_pct": max_size_growth_pct,
                "max_scenario_regression_pct": max_scenario_regression_pct,
            },
            "checks": checks,
            "failed_checks": failed_checks,
            "reasons": reasons,
        }

    has_threshold = any(
        val is not None
        for val in (min_speedup_pct, max_size_growth_pct, max_scenario_regression_pct)
    )

    if min_speedup_pct is not None:
        speedup_ok = median_speedup is not None and float(median_speedup) >= float(min_speedup_pct)
        detail = (
            f"median speedup {float(median_speedup):+.2f}% "
            f"{'meets' if speedup_ok else 'is below'} >= {min_speedup_pct:.2f}% threshold"
            if median_speedup is not None
            else "median speedup unavailable"
        )
        checks.append({"name": "min_speedup", "passed": speedup_ok, "detail": detail})
        reasons.append(detail)
        if not speedup_ok:
            failed_checks.append("min_speedup")

    if max_size_growth_pct is not None:
        size_ok = size_delta_pct is not None and float(size_delta_pct) <= float(max_size_growth_pct)
        detail = (
            f"size delta {float(size_delta_pct):+.2f}% "
            f"{'is within' if size_ok else 'exceeds'} <= {max_size_growth_pct:.2f}% growth limit"
            if size_delta_pct is not None
            else "size delta unavailable"
        )
        checks.append({"name": "max_size_growth", "passed": size_ok, "detail": detail})
        reasons.append(detail)
        if not size_ok:
            failed_checks.append("max_size_growth")

    if max_scenario_regression_pct is not None:
        for key in sorted(scenarios):
            row = scenarios[key]
            reg_pct = float(row.get("regression_pct", 0.0))
            ok = reg_pct <= float(max_scenario_regression_pct)
            check_name = f"max_scenario_regression:{key}"
            detail = (
                f"{key} regression {reg_pct:.2f}% "
                f"{'is within' if ok else 'exceeds'} <= {max_scenario_regression_pct:.2f}% limit"
            )
            checks.append({"name": check_name, "passed": ok, "detail": detail})
            if not ok:
                failed_checks.append(check_name)
                reasons.append(detail)

    passed = len(failed_checks) == 0
    if not has_threshold:
        decision = "informational" if passed else "reject"
    else:
        decision = "adopt" if passed else "reject"

    return {
        "passed": passed,
        "decision": decision,
        "thresholds": {
            "min_speedup_pct": min_speedup_pct,
            "max_size_growth_pct": max_size_growth_pct,
            "max_scenario_regression_pct": max_scenario_regression_pct,
        },
        "checks": checks,
        "failed_checks": failed_checks,
        "reasons": reasons,
    }


def find_profraw_files(profraw_dir: str | Path) -> list[Path]:
    """Return sorted list of `*.profraw` files under `profraw_dir`."""
    root = Path(profraw_dir)
    if not root.is_dir():
        return []
    return sorted(p for p in root.rglob("*.profraw") if p.is_file())


def clear_profraw_files(profraw_dir: str | Path) -> int:
    """Delete stale `*.profraw` files from `profraw_dir` before training."""
    removed = 0
    for path in find_profraw_files(profraw_dir):
        path.unlink()
        removed += 1
    return removed


def _default_run(
    cmd: Sequence[str],
    *,
    env: Mapping[str, str] | None = None,
    cwd: Path | None = None,
    input_text: str | None = None,
    capture: bool = False,
) -> subprocess.CompletedProcess[str]:
    merged_env = dict(os.environ)
    if env:
        merged_env.update(env)
    return subprocess.run(
        list(cmd),
        cwd=cwd,
        env=merged_env,
        input=input_text,
        text=True,
        capture_output=capture,
        check=True,
    )


def verify_parity(
    baseline_binary: Path,
    candidate_binary: Path,
    manifest_dir: Path,
    *,
    examples: Sequence[Path] = (),
    run_json_sample: bool = True,
    examples_dir: Path = DEFAULT_EXAMPLES_DIR,
) -> None:
    """Confirm PGO binary matches baseline stdout and exit code on smoke checks."""
    with tempfile.TemporaryDirectory(prefix="pgo-parity-") as tmp:
        noop = Path(tmp) / "noop.program"
        noop.write_text(DEFAULT_NOOP_PROGRAM, encoding="utf-8")
        cases: list[tuple[list[str], str | None]] = [
            (["--version"], None),
            (["run", str(noop), "--manifest-dir", str(manifest_dir)], None),
        ]
        sample_prog = examples_dir / DEFAULT_JSON_SAMPLE_PROGRAM
        if run_json_sample and sample_prog.is_file():
            cases.append((["run", str(sample_prog)], DEFAULT_JSON_SAMPLE))
        for args, stdin_text in cases:
            b_res = subprocess.run(
                [str(baseline_binary), *args],
                input=stdin_text,
                capture_output=True,
                text=True,
                check=False,
            )
            c_res = subprocess.run(
                [str(candidate_binary), *args],
                input=stdin_text,
                capture_output=True,
                text=True,
                check=False,
            )
            if (b_res.returncode, b_res.stdout) != (c_res.returncode, c_res.stdout):
                raise RuntimeError(
                    f"PGO parity mismatch for {args}: "
                    f"baseline=({b_res.returncode}, {b_res.stdout!r}) "
                    f"pgo=({c_res.returncode}, {c_res.stdout!r})"
                )

    for program in examples:
        res = subprocess.run(
            [str(candidate_binary), "check", str(program)],
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(
                f"PGO binary failed `check` on {program}: {res.stderr.strip()}"
            )


def load_json_object(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"{path}: expected a JSON object")
    return data


def _format_pct(value: float | int | None) -> str:
    if value is None:
        return "n/a"
    return f"{float(value):+.2f}%"


def _format_bytes(value: int | None) -> str:
    if value is None:
        return "n/a"
    return f"{value:,}"


def render_markdown_report(report: Mapping[str, Any]) -> str:
    """Render a concise GitHub-flavored Markdown report for CI summaries."""
    labels = report.get("labels") or {}
    baseline_label = labels.get("baseline", DEFAULT_BASELINE_LABEL)
    candidate_label = labels.get("candidate", DEFAULT_CANDIDATE_LABEL)
    decision = str(report.get("decision", "unknown")).upper()
    status = str(report.get("status", "unknown"))

    lines = [
        f"## PGO ({candidate_label} vs {baseline_label}): `{decision}`",
        "",
        f"Status: `{status}`",
        "",
    ]

    if status == "skipped":
        reason = report.get("reason") or "required tooling unavailable"
        lines.append(f"Skipped: {reason}")
        missing = report.get("missing_tools") or []
        if missing:
            lines.append(f"Missing tools: {', '.join(missing)}")
        return "\n".join(lines) + "\n"

    plan = report.get("plan")
    if status == "dry-run" and isinstance(plan, Mapping):
        lines.extend(
            [
                "### Dry-Run Plan",
                "",
                f"- Training scenarios: {', '.join(f'`{s}`' for s in plan.get('training_scenarios', []))}",
                f"- Comparison scenarios: {', '.join(f'`{s}`' for s in plan.get('compare_scenarios', []))}",
                f"- `-Cprofile-generate` RUSTFLAGS: `{plan.get('rustflags', {}).get('generate', '')}`",
                f"- `-Cprofile-use` RUSTFLAGS: `{plan.get('rustflags', {}).get('use', '')}`",
                "",
                "| # | phase | step | description |",
                "|---:|---|---|---|",
            ]
        )
        for idx, step in enumerate(plan.get("steps", []), start=1):
            lines.append(
                f"| {idx} | `{step['phase']}` | `{step['id']}` | {step['description']} |"
            )
        lines.append("")
        return "\n".join(lines)

    comparison = report.get("comparison") or {}
    size = comparison.get("size") or {}
    if size:
        lines.extend(
            [
                "### Binary Size & Sections",
                "",
                (
                    f"- File size: `{_format_bytes(size.get('baseline_bytes'))}` -> "
                    f"`{_format_bytes(size.get('candidate_bytes'))}` bytes "
                    f"(`{size.get('delta_bytes', 0):+,}` bytes, `{_format_pct(size.get('delta_pct'))}`)"
                ),
                "",
            ]
        )
    sections = comparison.get("sections") or {}
    if sections:
        lines.extend(
            [
                f"| section | {baseline_label} bytes | {candidate_label} bytes | delta bytes | delta % |",
                "|---|---:|---:|---:|---:|",
            ]
        )
        for sec_name in (".text", ".rodata", ".data", ".bss", "total"):
            row = sections.get(sec_name)
            if not row:
                continue
            delta_b = row.get("delta_bytes")
            delta_b_str = f"{delta_b:+,}" if isinstance(delta_b, int) else "n/a"
            lines.append(
                f"| `{sec_name}` | {_format_bytes(row.get('baseline_bytes'))} | "
                f"{_format_bytes(row.get('candidate_bytes'))} | {delta_b_str} | "
                f"{_format_pct(row.get('delta_pct'))} |"
            )
        lines.append("")

    latency = comparison.get("latency") or {}
    scenarios = latency.get("scenarios") or {}
    if latency:
        lines.extend(
            [
                "### Workload Latency",
                "",
                f"- Aggregate median speedup: `{_format_pct(latency.get('median_speedup_pct'))}`",
            ]
        )
        if latency.get("geomean_speedup_ratio") is not None:
            lines.append(
                f"- Geometric mean speedup ratio: `{latency['geomean_speedup_ratio']:.4f}x`"
            )
        if latency.get("worst_regression_pct") is not None:
            lines.append(
                f"- Worst scenario regression: `{latency['worst_regression_pct']:.2f}%`"
            )
        lines.append("")
    if scenarios:
        lines.extend(
            [
                f"| scenario | {baseline_label} ms | {candidate_label} ms | speedup | source | instr delta |",
                "|---|---:|---:|---:|---|---:|",
            ]
        )
        for key in sorted(scenarios):
            row = scenarios[key]
            lines.append(
                f"| `{key}` | {row['baseline_ms']:.2f} | {row['candidate_ms']:.2f} | "
                f"{_format_pct(row.get('effective_speedup_pct'))} | {row['source']} | "
                f"{_format_pct(row.get('instructions_delta_pct'))} |"
            )
        lines.append("")

    perf = comparison.get("perf_counters") or {}
    perf_events = perf.get("events") or {}
    if perf_events:
        lines.extend(
            [
                "### Perf Stat Counters",
                "",
                f"- Status: baseline=`{perf.get('baseline_status')}`, candidate=`{perf.get('candidate_status')}`",
                "",
                f"| event | {baseline_label} | {candidate_label} | delta % |",
                "|---|---:|---:|---:|",
            ]
        )
        for event, row in sorted(perf_events.items()):
            b_val = "n/a" if row.get("baseline") is None else f"{row['baseline']:,}"
            c_val = "n/a" if row.get("candidate") is None else f"{row['candidate']:,}"
            lines.append(
                f"| `{event}` | {b_val} | {c_val} | {_format_pct(row.get('delta_pct'))} |"
            )
        lines.append("")

    gates = report.get("gates") or {}
    checks = gates.get("checks") or []
    if checks:
        lines.extend(["### Gate Checks", ""])
        for check in checks:
            mark = "PASS" if check.get("passed") else "FAIL"
            lines.append(f"- [{mark}] `{check['name']}`: {check['detail']}")
        lines.append("")

    notes = report.get("notes") or []
    if notes:
        lines.extend(["### Notes", ""])
        for note in notes:
            lines.append(f"- {note}")
        lines.append("")

    return "\n".join(lines)


def _write_outputs(
    report: Mapping[str, Any],
    *,
    json_out: Path | None,
    markdown_out: Path | None,
    stdout_format: str,
) -> None:
    json_text = json.dumps(report, indent=2, sort_keys=True) + "\n"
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
    baseline_label: str,
    candidate_label: str,
) -> dict[str, Any]:
    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "platform": {
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
            "python": platform.python_version(),
        },
        "status": status,
        "decision": decision,
        "labels": {
            "baseline": baseline_label,
            "candidate": candidate_label,
        },
        "notes": [],
    }


def _copy_executable(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst)
    dst.chmod(dst.stat().st_mode | stat.S_IXUSR)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Train, merge, rebuild, and compare a Linux PGO release build."
    )
    parser.add_argument("--bin", dest="bin_name", default=DEFAULT_BIN, help="Cargo binary target name.")
    parser.add_argument("--output-dir", type=Path, default=DEFAULT_OUTPUT_DIR)
    parser.add_argument("--profraw-dir", type=Path, default=None)
    parser.add_argument("--profdata", dest="profdata_path", type=Path, default=None)
    parser.add_argument("--manifest-dir", type=Path, default=DEFAULT_MANIFEST_DIR)
    parser.add_argument("--examples-dir", type=Path, default=DEFAULT_EXAMPLES_DIR)
    parser.add_argument("--target", default=None, help="Optional Cargo --target triple.")
    parser.add_argument("--features", default=None, help="Optional Cargo --features list.")
    parser.add_argument("--no-locked", dest="locked", action="store_false", default=True)
    parser.add_argument("--baseline-label", default=DEFAULT_BASELINE_LABEL)
    parser.add_argument("--candidate-label", default=DEFAULT_CANDIDATE_LABEL)
    parser.add_argument(
        "--scenario",
        "--only-training",
        dest="training_scenarios",
        action="append",
        default=None,
        help="Repeatable bash_compare scenario key for PGO training.",
    )
    parser.add_argument(
        "--category",
        dest="categories",
        action="append",
        choices=sorted(SCENARIO_CATEGORIES),
        default=None,
        help="Repeatable workload category to expand into training scenarios.",
    )
    parser.add_argument(
        "--only-compare",
        dest="compare_scenarios",
        action="append",
        default=None,
        help="Repeatable bash_compare scenario key for before/after comparison.",
    )
    parser.add_argument("--training-runs", type=int, default=DEFAULT_TRAINING_RUNS)
    parser.add_argument("--compare-runs", type=int, default=DEFAULT_COMPARE_RUNS)
    parser.add_argument("--warmup", type=int, default=DEFAULT_WARMUP)
    parser.add_argument("--profile-generate-flag", default=None)
    parser.add_argument("--profile-use-flag", default=None)
    parser.add_argument("--extra-rustflags", default=None)
    parser.add_argument(
        "--no-warn-missing-function",
        dest="warn_missing_function",
        action="store_false",
        default=True,
    )
    parser.add_argument("--sparse-merge", action="store_true", default=False)
    parser.add_argument("--no-examples", dest="check_examples", action="store_false", default=True)
    parser.add_argument("--no-json-sample", dest="run_json_sample", action="store_false", default=True)
    parser.add_argument("--no-paired-latency", dest="paired_latency", action="store_false", default=True)
    parser.add_argument("--no-perf-stat", dest="collect_perf", action="store_false", default=True)
    parser.add_argument(
        "--perf-event",
        dest="perf_events",
        action="append",
        default=None,
        help="Repeatable perf stat event (default: page-faults, instructions:u, icache-misses, branch-misses).",
    )
    parser.add_argument("--perf-repeat", type=int, default=DEFAULT_PERF_REPEAT)
    parser.add_argument("--min-speedup-pct", type=float, default=None)
    parser.add_argument("--max-size-growth-pct", type=float, default=None)
    parser.add_argument("--max-scenario-regression-pct", type=float, default=None)
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Validate configuration and emit full command plan without building or executing.",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Exit non-zero when configured regression, size, speedup, or profraw gates fail.",
    )
    parser.add_argument(
        "--allow-missing-tools",
        action="store_true",
        help="Emit a skipped report and exit 0 when cargo or llvm-profdata is unavailable.",
    )
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument(
        "--markdown-out",
        "--summary-out",
        dest="markdown_out",
        type=Path,
        default=None,
    )
    parser.add_argument(
        "--format",
        dest="stdout_format",
        choices=("markdown", "json"),
        default="markdown",
    )
    return parser


def main(
    argv: Sequence[str] | None = None,
    *,
    tool_detector: ToolDetector = detect_tools,
    command_runner: CommandRunner = _default_run,
) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.training_runs < 1 or args.compare_runs < 1 or args.warmup < 0 or args.perf_repeat < 1:
        print(
            "error: --training-runs, --compare-runs, and --perf-repeat must be >= 1; "
            "--warmup must be >= 0",
            file=sys.stderr,
        )
        return 2
    for flag_name, val in (
        ("--min-speedup-pct", args.min_speedup_pct),
        ("--max-size-growth-pct", args.max_size_growth_pct),
        ("--max-scenario-regression-pct", args.max_scenario_regression_pct),
    ):
        if val is not None and val < 0:
            print(f"error: {flag_name} cannot be negative", file=sys.stderr)
            return 2

    try:
        training_scenarios = select_training_scenarios(
            args.training_scenarios,
            categories=args.categories,
        )
        compare_scenarios = (
            select_training_scenarios(args.compare_scenarios)
            if args.compare_scenarios
            else list(DEFAULT_COMPARE_SCENARIOS)
        )
        paths = resolve_paths(
            args.output_dir,
            profraw_dir=args.profraw_dir,
            profdata_path=args.profdata_path,
            manifest_dir=args.manifest_dir,
            examples_dir=args.examples_dir,
            bin_name=args.bin_name,
            target=args.target,
        )
        tools = tool_detector()
        perf_events = tuple(args.perf_events) if args.perf_events else DEFAULT_PERF_EVENTS
        plan = build_execution_plan(
            paths,
            tools=tools,
            training_scenarios=training_scenarios,
            compare_scenarios=compare_scenarios,
            training_runs=args.training_runs,
            compare_runs=args.compare_runs,
            warmup=args.warmup,
            bin_name=args.bin_name,
            locked=args.locked,
            target=args.target,
            features=args.features,
            extra_rustflags=args.extra_rustflags,
            profile_generate_flag=args.profile_generate_flag,
            profile_use_flag=args.profile_use_flag,
            warn_missing_function=args.warn_missing_function,
            sparse_merge=args.sparse_merge,
            check_examples=args.check_examples,
            run_json_sample=args.run_json_sample,
            paired_latency=args.paired_latency,
            collect_perf=args.collect_perf,
            perf_events=perf_events,
            perf_repeat=args.perf_repeat,
            baseline_label=args.baseline_label,
            candidate_label=args.candidate_label,
            min_speedup_pct=args.min_speedup_pct,
            max_size_growth_pct=args.max_size_growth_pct,
            max_scenario_regression_pct=args.max_scenario_regression_pct,
        )
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    if args.dry_run:
        report = _base_report(
            status="dry-run",
            decision="dry-run",
            baseline_label=args.baseline_label,
            candidate_label=args.candidate_label,
        )
        report["tools"] = dict(tools)
        report["plan"] = plan
        report["notes"].append("Dry run completed; no builds or benchmarks were executed.")
        _write_outputs(
            report,
            json_out=args.json_out,
            markdown_out=args.markdown_out,
            stdout_format=args.stdout_format,
        )
        return 0

    missing = missing_required_tools(tools)
    if missing:
        report = _base_report(
            status="skipped",
            decision="skipped",
            baseline_label=args.baseline_label,
            candidate_label=args.candidate_label,
        )
        report["reason"] = f"missing required PGO tools: {', '.join(missing)}"
        report["tools"] = dict(tools)
        report["missing_tools"] = missing
        _write_outputs(
            report,
            json_out=args.json_out,
            markdown_out=args.markdown_out,
            stdout_format=args.stdout_format,
        )
        return 0 if args.allow_missing_tools else 2

    if not paths.manifest_dir.is_dir():
        print(f"error: manifest directory {paths.manifest_dir} does not exist", file=sys.stderr)
        return 1

    cargo_bin = tools["cargo"]
    profdata_bin = tools["llvm-profdata"]
    assert cargo_bin and profdata_bin

    paths.output_dir.mkdir(parents=True, exist_ok=True)
    paths.profraw_dir.mkdir(parents=True, exist_ok=True)
    clear_profraw_files(paths.profraw_dir)

    cargo_cmd = build_cargo_command(
        args.bin_name,
        cargo_binary=cargo_bin,
        locked=args.locked,
        target=args.target,
        features=args.features,
    )
    gen_flags = plan["rustflags"]["generate"]
    use_flags = plan["rustflags"]["use"]
    profile_file_pattern = plan["llvm_profile_file"]
    example_programs = (
        sorted(paths.examples_dir.glob("*.program"))
        if args.check_examples and paths.examples_dir.is_dir()
        else []
    )

    # 1. Build and measure unmodified baseline.
    base_env = {"RUSTFLAGS": args.extra_rustflags} if args.extra_rustflags else None
    command_runner(cargo_cmd, env=base_env)
    _copy_executable(paths.release_binary, paths.baseline_binary)
    baseline_sections = read_section_sizes(paths.baseline_binary, size_binary=tools.get("size"))
    baseline_bench_cmd = build_bash_compare_command(
        paths.baseline_binary,
        manifest_dir=paths.manifest_dir,
        runs=args.compare_runs,
        warmup=args.warmup,
        scenarios=compare_scenarios,
        json_out=paths.baseline_json,
    )
    command_runner(baseline_bench_cmd)
    baseline_perf = (
        collect_perf_stat(
            tools.get("perf"),
            paths.baseline_binary,
            paths.manifest_dir,
            events=perf_events,
            repeat=args.perf_repeat,
        )
        if args.collect_perf
        else None
    )

    # 2. Build instrumented release binary.
    command_runner(cargo_cmd, env={"RUSTFLAGS": gen_flags})
    _copy_executable(paths.release_binary, paths.instrumented_binary)

    # 3. Train on representative interpreter workloads.
    train_env = {"LLVM_PROFILE_FILE": profile_file_pattern}
    train_bench_cmd = build_bash_compare_command(
        paths.release_binary,
        manifest_dir=paths.manifest_dir,
        runs=args.training_runs,
        warmup=args.warmup,
        scenarios=training_scenarios,
        json_out=paths.training_json,
    )
    command_runner(train_bench_cmd, env=train_env)
    for program in example_programs:
        command_runner([str(paths.release_binary), "check", str(program)], env=train_env)
    json_sample_prog = paths.examples_dir / DEFAULT_JSON_SAMPLE_PROGRAM
    if args.run_json_sample and json_sample_prog.is_file():
        command_runner(
            [str(paths.release_binary), "run", str(json_sample_prog)],
            env=train_env,
            input_text=DEFAULT_JSON_SAMPLE,
            capture=True,
        )

    # 4. Verify raw profiles and merge with llvm-profdata.
    profraw_files = find_profraw_files(paths.profraw_dir)
    if not profraw_files:
        report = _base_report(
            status="failed",
            decision="no-profraw",
            baseline_label=args.baseline_label,
            candidate_label=args.candidate_label,
        )
        report["gates"] = evaluate_gates(
            {"latency": {"scenario_count": 0}},
            require_profraw=True,
            profraw_count=0,
        )
        report["notes"].append(f"No .profraw files produced in {paths.profraw_dir}")
        _write_outputs(
            report,
            json_out=args.json_out,
            markdown_out=args.markdown_out,
            stdout_format=args.stdout_format,
        )
        return 1

    merge_cmd = build_profdata_merge_command(
        [paths.profraw_dir],
        paths.profdata_path,
        llvm_profdata_binary=profdata_bin,
        sparse=args.sparse_merge,
    )
    command_runner(merge_cmd)

    # 5. Rebuild with merged profile.
    command_runner(cargo_cmd, env={"RUSTFLAGS": use_flags})
    _copy_executable(paths.release_binary, paths.pgo_binary)

    # 6. Verify parity and measure PGO build.
    verify_parity(
        paths.baseline_binary,
        paths.pgo_binary,
        paths.manifest_dir,
        examples=example_programs,
        run_json_sample=args.run_json_sample,
        examples_dir=paths.examples_dir,
    )
    candidate_sections = read_section_sizes(paths.pgo_binary, size_binary=tools.get("size"))
    pgo_bench_cmd = build_bash_compare_command(
        paths.pgo_binary,
        manifest_dir=paths.manifest_dir,
        runs=args.compare_runs,
        warmup=args.warmup,
        scenarios=compare_scenarios,
        json_out=paths.trained_json,
    )
    command_runner(pgo_bench_cmd)

    paired_deltas: dict[str, float] | None = None
    if args.paired_latency:
        paired_cmd = build_compare_latency_command(
            paths.baseline_binary,
            paths.pgo_binary,
            baseline_label=args.baseline_label,
            candidate_label=args.candidate_label,
            manifest_dir=paths.manifest_dir,
            runs=args.compare_runs,
            warmup=args.warmup,
            json_out=paths.paired_json,
        )
        command_runner(paired_cmd)
        if paths.paired_json.is_file():
            _, _, paired_deltas = extract_paired_latency_report(
                load_json_object(paths.paired_json)
            )

    candidate_perf = (
        collect_perf_stat(
            tools.get("perf"),
            paths.pgo_binary,
            paths.manifest_dir,
            events=perf_events,
            repeat=args.perf_repeat,
        )
        if args.collect_perf
        else None
    )

    baseline_lat, baseline_json_size, baseline_instr = extract_bash_compare_report(
        load_json_object(paths.baseline_json)
    )
    candidate_lat, candidate_json_size, candidate_instr = extract_bash_compare_report(
        load_json_object(paths.trained_json)
    )
    baseline_size = baseline_json_size or paths.baseline_binary.stat().st_size
    candidate_size = candidate_json_size or paths.pgo_binary.stat().st_size

    comparison = compare_results(
        baseline_lat,
        candidate_lat,
        baseline_size,
        candidate_size,
        paired_deltas_pct=paired_deltas,
        baseline_instructions=baseline_instr,
        candidate_instructions=candidate_instr,
        baseline_sections=baseline_sections,
        candidate_sections=candidate_sections,
        baseline_perf=baseline_perf,
        candidate_perf=candidate_perf,
    )
    gates = evaluate_gates(
        comparison,
        min_speedup_pct=args.min_speedup_pct,
        max_size_growth_pct=args.max_size_growth_pct,
        max_scenario_regression_pct=args.max_scenario_regression_pct,
        require_profraw=True,
        profraw_count=len(profraw_files),
    )

    report = _base_report(
        status="ok" if (gates["passed"] or not args.check) else "failed",
        decision=gates["decision"],
        baseline_label=args.baseline_label,
        candidate_label=args.candidate_label,
    )
    report["tools"] = dict(tools)
    report["paths"] = paths.as_dict()
    report["rustflags"] = plan["rustflags"]
    report["profraw_count"] = len(profraw_files)
    report["training_scenarios"] = training_scenarios
    report["compare_scenarios"] = compare_scenarios
    report["comparison"] = comparison
    report["gates"] = gates

    _write_outputs(
        report,
        json_out=args.json_out,
        markdown_out=args.markdown_out,
        stdout_format=args.stdout_format,
    )
    if args.check and not gates["passed"]:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
