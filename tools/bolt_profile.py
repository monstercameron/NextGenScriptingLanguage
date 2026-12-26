#!/usr/bin/env python3
"""BOLT profile collection, paired evaluation, and adopt/reject reporter.

Companion to tools/bash_compare.py and tools/compare_latency.py for GitHub
issue #289 ("Perf (codegen): Reorder hot code using BOLT profiles").

Supports three subcommands:
  probe     Detect perf, perf2bolt, llvm-bolt, size, and strip availability.
  evaluate  Evaluate baseline-vs-candidate latency and size JSON reports
            against the adopt/reject thresholds (default: >= 5.0% speedup
            without > 10.0% binary size growth).
  run       Run the Linux x86_64 BOLT workflow (profile wrapper with absolute
            paths -> perf2bolt -> llvm-bolt -> optional strip -> parity check
            -> baseline-vs-BOLT measurements -> structured JSON decision
            report), gracefully emitting a "skipped" report when perf,
            perf2bolt, or llvm-bolt are unavailable locally.

Python 3.9+, standard library only.
"""
from __future__ import annotations

import argparse
import glob
import json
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
from pathlib import Path
from typing import Any, Mapping, Sequence

SCHEMA_VERSION = 1
DEFAULT_MIN_SPEEDUP_PCT = 5.0
DEFAULT_MAX_SIZE_GROWTH_PCT = 10.0
DEFAULT_WORKLOAD_SCENARIOS = (
    "startup",
    "builtin_loop",
    "spawn_loop",
    "text_upper",
    "json_get",
    "pipeline_5",
)
DEFAULT_COMPARE_SCENARIOS = (
    "startup",
    "builtin_loop",
    "text_upper",
    "json_get",
)
BOLT_REQUIRED_TOOLS = ("perf", "perf2bolt", "llvm-bolt")
ALL_TOOLS = ("perf", "perf2bolt", "llvm-bolt", "size", "strip")
DEFAULT_EXTRA_BIN_PATTERNS = ("/usr/lib/llvm-*/bin",)

REPO_ROOT = Path(__file__).resolve().parents[1]
BASH_COMPARE = REPO_ROOT / "tools" / "bash_compare.py"
COMPARE_LATENCY = REPO_ROOT / "tools" / "compare_latency.py"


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
    """Locate BOLT/profiling tools on PATH or standard LLVM bin directories."""
    search_parts: list[str] = []
    effective_path = os.environ.get("PATH", "") if path_env is None else path_env
    if effective_path:
        search_parts.append(effective_path)
    if path_env is None or extra_dirs is not None:
        search_parts.extend(_llvm_extra_dirs(extra_dirs))
    search_path = os.pathsep.join(search_parts) if search_parts else ""
    found: dict[str, str | None] = {}
    for tool in required:
        found[tool] = shutil.which(tool, path=search_path) if search_path else None
    return found


def missing_bolt_tools(tools: Mapping[str, str | None]) -> list[str]:
    """Return sorted list of required BOLT tools that are absent."""
    return sorted(name for name in BOLT_REQUIRED_TOOLS if not tools.get(name))


def parse_size_a_text(text: str) -> dict[str, Any]:
    """Parse `size -A` output into section sizes and summary byte counts."""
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
    size_binary: str | None = None,
) -> dict[str, Any] | None:
    """Run `size -A` on binary if available, returning parsed section sizes."""
    tool = size_binary or shutil.which("size")
    if not tool:
        return None
    result = subprocess.run(
        [tool, "-A", str(binary)],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        return None
    parsed = parse_size_a_text(result.stdout)
    return parsed if parsed["sections"] or parsed["total_bytes"] is not None else None


def extract_single_report(data: Mapping[str, Any]) -> tuple[dict[str, float], int | None]:
    """Extract {scenario: median_ms} and binary byte size from a bash_compare JSON."""
    latencies: dict[str, float] = {}
    results = data.get("results")
    if isinstance(results, list):
        for row in results:
            if not isinstance(row, Mapping):
                continue
            key = row.get("key")
            execute = row.get("execute")
            if isinstance(key, str) and isinstance(execute, Mapping):
                median_ms = execute.get("median_ms")
                if isinstance(median_ms, (int, float)) and not isinstance(median_ms, bool):
                    latencies[key] = float(median_ms)
    elif isinstance(results, Mapping):
        for key, value in results.items():
            if isinstance(key, str) and isinstance(value, Mapping):
                median_ms = value.get("median_ms")
                if isinstance(median_ms, (int, float)) and not isinstance(median_ms, bool):
                    latencies[key] = float(median_ms)
    size_bytes: int | None = None
    sizes = data.get("sizes")
    if isinstance(sizes, Mapping):
        raw_size = sizes.get("execute")
        if isinstance(raw_size, int) and not isinstance(raw_size, bool) and raw_size > 0:
            size_bytes = raw_size
    return latencies, size_bytes


def extract_paired_report(
    data: Mapping[str, Any],
) -> tuple[dict[str, float], dict[str, float], dict[str, float]]:
    """Extract baseline_ms, candidate_ms, and paired_delta_pct_median maps.

    Accepts tools/compare_latency.py JSON or {"scenarios": {...}} JSON.
    """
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

    scenarios = data.get("scenarios")
    if isinstance(scenarios, Mapping):
        for key, entry in scenarios.items():
            if not isinstance(key, str) or not isinstance(entry, Mapping):
                continue
            b_val = entry.get("baseline_ms", entry.get("baseline_median_ms"))
            c_val = entry.get("candidate_ms", entry.get("candidate_median_ms"))
            d_val = entry.get("paired_delta_pct_median")
            if isinstance(b_val, (int, float)) and not isinstance(b_val, bool):
                baseline[key] = float(b_val)
            if isinstance(c_val, (int, float)) and not isinstance(c_val, bool):
                candidate[key] = float(c_val)
            if isinstance(d_val, (int, float)) and not isinstance(d_val, bool):
                paired_deltas[key] = float(d_val)

    return baseline, candidate, paired_deltas


def load_json_file(path: str | Path) -> dict[str, Any]:
    """Load a JSON object from disk."""
    raw = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"{path}: expected a JSON object")
    return raw


def compute_speedup_pct(baseline_ms: float, candidate_ms: float) -> float:
    """Return latency speedup percentage (positive = faster, negative = slower)."""
    if baseline_ms <= 0:
        raise ValueError(f"baseline latency must be positive, got {baseline_ms}")
    if candidate_ms < 0:
        raise ValueError(f"candidate latency cannot be negative, got {candidate_ms}")
    return (baseline_ms - candidate_ms) / baseline_ms * 100.0


def evaluate_pair(
    baseline_latencies: Mapping[str, float],
    candidate_latencies: Mapping[str, float],
    baseline_size_bytes: int,
    candidate_size_bytes: int,
    *,
    min_speedup_pct: float = DEFAULT_MIN_SPEEDUP_PCT,
    max_size_growth_pct: float = DEFAULT_MAX_SIZE_GROWTH_PCT,
    baseline_label: str = "unmodified",
    candidate_label: str = "bolt",
    baseline_sections: Mapping[str, Any] | None = None,
    candidate_sections: Mapping[str, Any] | None = None,
    paired_deltas_pct: Mapping[str, float] | None = None,
    perf_counters: Mapping[str, Any] | None = None,
    metadata: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    """Evaluate baseline vs candidate latency and binary size against thresholds.

    Adopt rule:
      - aggregate speedup_pct >= min_speedup_pct (default 5.0%)
      - size delta_pct <= max_size_growth_pct (default 10.0%; shrinkage passes)
      - at least one overlapping scenario
    """
    if baseline_size_bytes <= 0 or candidate_size_bytes <= 0:
        raise ValueError("baseline and candidate binary sizes must be positive")
    if min_speedup_pct < 0:
        raise ValueError("min_speedup_pct cannot be negative")
    if max_size_growth_pct < 0:
        raise ValueError("max_size_growth_pct cannot be negative")

    size_delta_bytes = candidate_size_bytes - baseline_size_bytes
    size_delta_pct = size_delta_bytes / baseline_size_bytes * 100.0
    size_ok = size_delta_pct <= max_size_growth_pct

    common_keys = sorted(set(baseline_latencies) & set(candidate_latencies))
    scenario_rows: dict[str, dict[str, Any]] = {}
    effective_speedups: list[float] = []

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
        chosen_speedup = paired_speedup if paired_speedup is not None else median_speedup
        effective_speedups.append(chosen_speedup)
        scenario_rows[key] = {
            "baseline_ms": round(b_ms, 6),
            "candidate_ms": round(c_ms, 6),
            "delta_ms": round(delta_ms, 6),
            "delta_pct": round(delta_pct, 4),
            "speedup_pct": round(median_speedup, 4),
            "paired_delta_pct_median": round(paired_delta, 4) if paired_delta is not None else None,
            "paired_speedup_pct": round(paired_speedup, 4) if paired_speedup is not None else None,
            "effective_speedup_pct": round(chosen_speedup, 4),
            "source": "paired" if paired_speedup is not None else "median",
        }

    reasons: list[str] = []
    if not common_keys:
        decision = "inconclusive"
        aggregate_speedup_pct = None
        min_observed_speedup_pct = None
        max_observed_speedup_pct = None
        speedup_ok = False
        reasons.append("no overlapping latency scenarios to evaluate")
    else:
        aggregate_speedup_pct = statistics.median(effective_speedups)
        min_observed_speedup_pct = min(effective_speedups)
        max_observed_speedup_pct = max(effective_speedups)
        speedup_ok = aggregate_speedup_pct >= min_speedup_pct
        if speedup_ok:
            reasons.append(
                f"speedup {aggregate_speedup_pct:+.2f}% meets >= {min_speedup_pct:.2f}% threshold"
            )
        else:
            reasons.append(
                f"speedup {aggregate_speedup_pct:+.2f}% is below >= {min_speedup_pct:.2f}% threshold"
            )
        if size_ok:
            reasons.append(
                f"size delta {size_delta_pct:+.2f}% is within <= {max_size_growth_pct:.2f}% growth limit"
            )
        else:
            reasons.append(
                f"size delta {size_delta_pct:+.2f}% exceeds <= {max_size_growth_pct:.2f}% growth limit"
            )
        decision = "adopt" if (speedup_ok and size_ok) else "reject"

    sections_summary: dict[str, Any] | None = None
    if baseline_sections is not None or candidate_sections is not None:
        b_text = baseline_sections.get("text_bytes") if baseline_sections else None
        c_text = candidate_sections.get("text_bytes") if candidate_sections else None
        text_delta_bytes = (
            c_text - b_text
            if isinstance(b_text, int) and isinstance(c_text, int)
            else None
        )
        sections_summary = {
            "baseline_text_bytes": b_text,
            "candidate_text_bytes": c_text,
            "text_delta_bytes": text_delta_bytes,
            "baseline_total_bytes": baseline_sections.get("total_bytes") if baseline_sections else None,
            "candidate_total_bytes": candidate_sections.get("total_bytes") if candidate_sections else None,
        }

    return {
        "schema_version": SCHEMA_VERSION,
        "status": "evaluated",
        "decision": decision,
        "labels": {
            "baseline": baseline_label,
            "candidate": candidate_label,
        },
        "thresholds": {
            "min_speedup_pct": min_speedup_pct,
            "max_size_growth_pct": max_size_growth_pct,
        },
        "latency": {
            "scenario_count": len(common_keys),
            "median_speedup_pct": (
                round(aggregate_speedup_pct, 4) if aggregate_speedup_pct is not None else None
            ),
            "min_speedup_pct": (
                round(min_observed_speedup_pct, 4) if min_observed_speedup_pct is not None else None
            ),
            "max_speedup_pct": (
                round(max_observed_speedup_pct, 4) if max_observed_speedup_pct is not None else None
            ),
            "meets_threshold": speedup_ok,
            "scenarios": scenario_rows,
        },
        "size": {
            "baseline_bytes": baseline_size_bytes,
            "candidate_bytes": candidate_size_bytes,
            "delta_bytes": size_delta_bytes,
            "delta_pct": round(size_delta_pct, 4),
            "meets_threshold": size_ok,
        },
        "sections": sections_summary,
        "perf_counters": dict(perf_counters) if perf_counters else None,
        "reasons": reasons,
        "metadata": dict(metadata) if metadata else {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
        },
    }


def build_skipped_report(
    reason: str,
    tools: Mapping[str, str | None],
    *,
    baseline_label: str = "unmodified",
    candidate_label: str = "bolt",
    thresholds: Mapping[str, float] | None = None,
) -> dict[str, Any]:
    """Construct a structured JSON report when BOLT/perf tooling is unavailable."""
    return {
        "schema_version": SCHEMA_VERSION,
        "status": "skipped",
        "decision": "skipped",
        "reason": reason,
        "labels": {
            "baseline": baseline_label,
            "candidate": candidate_label,
        },
        "thresholds": dict(thresholds) if thresholds is not None else {
            "min_speedup_pct": DEFAULT_MIN_SPEEDUP_PCT,
            "max_size_growth_pct": DEFAULT_MAX_SIZE_GROWTH_PCT,
        },
        "tools": dict(tools),
        "missing_tools": missing_bolt_tools(tools),
        "metadata": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
        },
    }


def render_markdown_summary(report: Mapping[str, Any]) -> str:
    """Render a concise Markdown summary suitable for GITHUB_STEP_SUMMARY."""
    labels = report.get("labels", {})
    baseline_label = labels.get("baseline", "unmodified")
    candidate_label = labels.get("candidate", "bolt")
    decision = str(report.get("decision", "unknown")).upper()
    thresholds = report.get("thresholds", {})
    lines = [
        f"## {candidate_label.upper()} vs {baseline_label} decision: `{decision}`",
        "",
        (
            f"Thresholds: speedup >= `{thresholds.get('min_speedup_pct', DEFAULT_MIN_SPEEDUP_PCT):.2f}%`, "
            f"size growth <= `{thresholds.get('max_size_growth_pct', DEFAULT_MAX_SIZE_GROWTH_PCT):.2f}%`."
        ),
        "",
    ]

    if report.get("status") == "skipped":
        lines.append(f"Skipped: {report.get('reason', 'required tools unavailable')}")
        missing = report.get("missing_tools") or []
        if missing:
            lines.append(f"Missing tools: {', '.join(missing)}")
        return "\n".join(lines) + "\n"

    size = report.get("size", {})
    lines += [
        f"- Binary size: `{size.get('baseline_bytes')}` -> `{size.get('candidate_bytes')}` bytes "
        f"(`{size.get('delta_bytes', 0):+d}` bytes, `{size.get('delta_pct', 0.0):+.2f}%`)",
    ]
    latency = report.get("latency", {})
    med_speedup = latency.get("median_speedup_pct")
    if med_speedup is not None:
        lines.append(f"- Aggregate median speedup: `{med_speedup:+.2f}%`")
    lines.append("")

    scenarios = latency.get("scenarios") or {}
    if scenarios:
        lines += [
            f"| scenario | {baseline_label} ms | {candidate_label} ms | speedup | source |",
            "|---|---:|---:|---:|---|",
        ]
        for key, row in sorted(scenarios.items()):
            lines.append(
                f"| `{key}` | {row['baseline_ms']:.2f} | {row['candidate_ms']:.2f} | "
                f"{row['effective_speedup_pct']:+.2f}% | {row['source']} |"
            )
        lines.append("")

    reasons = report.get("reasons") or []
    if reasons:
        lines.append("Reasons:")
        for reason in reasons:
            lines.append(f"- {reason}")
        lines.append("")
    return "\n".join(lines)


def write_profile_wrapper(
    wrapper_path: str | Path,
    perf_binary: str,
    target_binary: str | Path,
    perf_data_path: str | Path,
    *,
    use_lbr: bool = True,
) -> Path:
    """Write an executable perf wrapper using absolute paths.

    Using resolved absolute paths ensures the wrapper works even when callers
    such as tools/bash_compare.py execute it from a temporary working directory.
    """
    wrapper = Path(wrapper_path).resolve()
    target = Path(target_binary).resolve()
    perf_data = Path(perf_data_path).resolve()
    perf_data.parent.mkdir(parents=True, exist_ok=True)
    wrapper.parent.mkdir(parents=True, exist_ok=True)

    record_args = [perf_binary, "record"]
    if use_lbr:
        record_args.extend(["-e", "cycles:u", "-j", "any,u"])
    else:
        record_args.extend(["-e", "cycles:u"])
    record_args.extend(["--append", "-o", str(perf_data), "--", str(target)])
    quoted_cmd = " ".join(shlex.quote(arg) for arg in record_args)
    wrapper.write_text(f'#!/bin/sh\nexec {quoted_cmd} "$@"\n', encoding="utf-8")
    current_mode = wrapper.stat().st_mode
    wrapper.chmod(current_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return wrapper


def probe_perf_lbr(perf_binary: str, target_binary: str | Path) -> bool:
    """Return True if `perf record -e cycles:u -j any,u` works on this host."""
    with tempfile.TemporaryDirectory(prefix="bolt-lbr-probe-") as tmp:
        probe_data = Path(tmp) / "probe.perf.data"
        result = subprocess.run(
            [
                perf_binary,
                "record",
                "-e",
                "cycles:u",
                "-j",
                "any,u",
                "-o",
                str(probe_data),
                "--",
                str(target_binary),
                "--version",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        return result.returncode == 0 and probe_data.is_file() and probe_data.stat().st_size > 0


def collect_perf_stat(
    perf_binary: str | None,
    binary: str | Path,
    manifest_dir: str | Path,
) -> dict[str, Any] | None:
    """Best-effort perf stat for page-faults, instructions:u, and icache-misses."""
    if not perf_binary:
        return None
    with tempfile.TemporaryDirectory(prefix="bolt-perf-stat-") as tmp:
        program = Path(tmp) / "startup.program"
        program.write_text('use value ""\n', encoding="utf-8")
        result = subprocess.run(
            [
                perf_binary,
                "stat",
                "-x,",
                "-e",
                "page-faults,instructions:u,icache-misses",
                "--",
                str(binary),
                "run",
                str(program),
                "--manifest-dir",
                str(manifest_dir),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode != 0:
            return {"status": "unavailable", "stderr": result.stderr.strip()[:400]}
        counters: dict[str, int | str] = {}
        for line in result.stderr.splitlines():
            parts = line.split(",")
            if len(parts) < 3:
                continue
            value_raw, _unit, event = parts[0].strip(), parts[1].strip(), parts[2].strip()
            if not event:
                continue
            if value_raw.isdigit():
                counters[event] = int(value_raw)
            else:
                counters[event] = value_raw
        return {"status": "ok", "counters": counters}


def verify_parity(
    baseline_binary: str | Path,
    candidate_binary: str | Path,
    manifest_dir: str | Path,
) -> None:
    """Confirm candidate matches baseline exit code and stdout on smoke programs."""
    with tempfile.TemporaryDirectory(prefix="bolt-parity-") as tmp:
        smoke = Path(tmp) / "smoke.program"
        smoke.write_text('use value "parity-ok"\n', encoding="utf-8")
        cases = [
            ["--version"],
            ["run", str(smoke), "--manifest-dir", str(manifest_dir)],
        ]
        for args in cases:
            b_res = subprocess.run(
                [str(baseline_binary), *args],
                capture_output=True,
                text=True,
                check=False,
            )
            c_res = subprocess.run(
                [str(candidate_binary), *args],
                capture_output=True,
                text=True,
                check=False,
            )
            if (b_res.returncode, b_res.stdout) != (c_res.returncode, c_res.stdout):
                raise RuntimeError(
                    f"parity mismatch for {args}: "
                    f"baseline=({b_res.returncode}, {b_res.stdout!r}) "
                    f"candidate=({c_res.returncode}, {c_res.stdout!r})"
                )


def _write_outputs(
    report: Mapping[str, Any],
    json_out: Path | None,
    summary_out: Path | None,
) -> None:
    payload = json.dumps(report, indent=2, sort_keys=True) + "\n"
    if json_out is not None:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        json_out.write_text(payload, encoding="utf-8")
    markdown = render_markdown_summary(report)
    if summary_out is not None:
        summary_out.parent.mkdir(parents=True, exist_ok=True)
        with open(summary_out, "a", encoding="utf-8") as handle:
            handle.write(markdown)


def _cmd_probe(args: argparse.Namespace) -> int:
    tools = detect_tools()
    missing = missing_bolt_tools(tools)
    payload = {
        "schema_version": SCHEMA_VERSION,
        "ready": len(missing) == 0,
        "tools": tools,
        "missing_tools": missing,
    }
    text = json.dumps(payload, indent=2, sort_keys=True) + "\n"
    print(text, end="")
    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(text, encoding="utf-8")
    return 0


def _cmd_evaluate(args: argparse.Namespace) -> int:
    baseline_data = load_json_file(args.baseline_json)
    candidate_data = load_json_file(args.candidate_json)
    baseline_lat, baseline_json_size = extract_single_report(baseline_data)
    candidate_lat, candidate_json_size = extract_single_report(candidate_data)

    paired_deltas: dict[str, float] | None = None
    if args.paired_json is not None:
        paired_data = load_json_file(args.paired_json)
        p_base, p_cand, p_deltas = extract_paired_report(paired_data)
        for key, val in p_base.items():
            baseline_lat.setdefault(key, val)
        for key, val in p_cand.items():
            candidate_lat.setdefault(key, val)
        paired_deltas = p_deltas or None

    baseline_size = args.baseline_size
    if baseline_size is None and args.baseline_binary is not None:
        baseline_size = Path(args.baseline_binary).stat().st_size
    if baseline_size is None:
        baseline_size = baseline_json_size

    candidate_size = args.candidate_size
    if candidate_size is None and args.candidate_binary is not None:
        candidate_size = Path(args.candidate_binary).stat().st_size
    if candidate_size is None:
        candidate_size = candidate_json_size

    if baseline_size is None or candidate_size is None:
        print(
            "error: could not determine baseline/candidate binary sizes; "
            "pass --baseline-binary/--candidate-binary or --baseline-size/--candidate-size",
            file=sys.stderr,
        )
        return 1

    baseline_sections = (
        read_section_sizes(args.baseline_binary) if args.baseline_binary is not None else None
    )
    candidate_sections = (
        read_section_sizes(args.candidate_binary) if args.candidate_binary is not None else None
    )

    try:
        report = evaluate_pair(
            baseline_lat,
            candidate_lat,
            baseline_size,
            candidate_size,
            min_speedup_pct=args.min_speedup_pct,
            max_size_growth_pct=args.max_size_growth_pct,
            baseline_label=args.baseline_label,
            candidate_label=args.candidate_label,
            baseline_sections=baseline_sections,
            candidate_sections=candidate_sections,
            paired_deltas_pct=paired_deltas,
        )
    except ValueError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1

    _write_outputs(report, args.json_out, args.summary_out)
    print(render_markdown_summary(report), end="")
    if args.require_adopt and report["decision"] != "adopt":
        return 1
    return 0


def _run_checked(cmd: Sequence[str], *, cwd: Path | None = None) -> None:
    subprocess.run(list(cmd), cwd=cwd, check=True)


def _cmd_run(args: argparse.Namespace) -> int:
    tools = detect_tools()
    missing = missing_bolt_tools(tools)
    thresholds = {
        "min_speedup_pct": args.min_speedup_pct,
        "max_size_growth_pct": args.max_size_growth_pct,
    }
    if missing:
        report = build_skipped_report(
            f"missing required BOLT tools: {', '.join(missing)}",
            tools,
            baseline_label=args.baseline_label,
            candidate_label=args.candidate_label,
            thresholds=thresholds,
        )
        _write_outputs(report, args.json_out, args.summary_out)
        print(render_markdown_summary(report), end="")
        return 0 if args.allow_missing_tools else 2

    binary = Path(args.binary).resolve()
    if not binary.is_file():
        print(f"error: input binary {binary} does not exist", file=sys.stderr)
        return 1
    manifest_dir = Path(args.manifest_dir).resolve()
    if not manifest_dir.is_dir():
        print(f"error: manifest directory {manifest_dir} does not exist", file=sys.stderr)
        return 1

    output_dir = Path(args.output_dir).resolve()
    output_dir.mkdir(parents=True, exist_ok=True)

    unmodified = output_dir / "execute-unmodified"
    shutil.copy2(binary, unmodified)
    unmodified.chmod(unmodified.stat().st_mode | stat.S_IXUSR)

    perf_data = output_dir / "execute.perf.data"
    if perf_data.exists():
        perf_data.unlink()
    fdata = output_dir / "execute.fdata"
    bolt_bin = output_dir / "execute-bolt"
    wrapper = output_dir / "profile-execute"

    perf_bin = tools["perf"]
    perf2bolt_bin = tools["perf2bolt"]
    llvm_bolt_bin = tools["llvm-bolt"]
    assert perf_bin and perf2bolt_bin and llvm_bolt_bin

    use_lbr = probe_perf_lbr(perf_bin, unmodified)
    write_profile_wrapper(wrapper, perf_bin, unmodified, perf_data, use_lbr=use_lbr)

    training_scenarios = args.training_scenarios or list(DEFAULT_WORKLOAD_SCENARIOS)
    compare_scenarios = args.compare_scenarios or list(DEFAULT_COMPARE_SCENARIOS)

    training_json = output_dir / "bolt-training.json"
    training_cmd = [
        sys.executable,
        str(BASH_COMPARE),
        str(wrapper),
        "--manifest-dir",
        str(manifest_dir),
        "--runs",
        str(args.training_runs),
        "--warmup",
        str(args.warmup),
        "--json-out",
        str(training_json),
    ]
    for scenario in training_scenarios:
        training_cmd.extend(["--only", scenario])
    _run_checked(training_cmd)

    if not perf_data.is_file() or perf_data.stat().st_size == 0:
        raise RuntimeError(f"perf profile {perf_data} was not created or is empty")

    perf2bolt_cmd = [
        perf2bolt_bin,
        str(unmodified),
        "-p",
        str(perf_data),
        "-o",
        str(fdata),
    ]
    if not use_lbr:
        perf2bolt_cmd.append("-nl")
    _run_checked(perf2bolt_cmd)

    bolt_cmd = [
        llvm_bolt_bin,
        str(unmodified),
        "-o",
        str(bolt_bin),
        f"-data={fdata}",
        "-reorder-blocks=cache+",
        "-reorder-functions=hfsort+",
        "-split-functions",
        "-split-all-cold",
        "-dyno-stats",
    ]
    _run_checked(bolt_cmd)
    bolt_bin.chmod(bolt_bin.stat().st_mode | stat.S_IXUSR)

    eval_unmodified = unmodified
    eval_bolt = bolt_bin
    if args.strip and tools.get("strip"):
        strip_bin = tools["strip"]
        eval_unmodified = output_dir / "execute-unmodified-stripped"
        eval_bolt = output_dir / "execute-bolt-stripped"
        shutil.copy2(unmodified, eval_unmodified)
        shutil.copy2(bolt_bin, eval_bolt)
        _run_checked([strip_bin, str(eval_unmodified)])
        _run_checked([strip_bin, str(eval_bolt)])

    verify_parity(eval_unmodified, eval_bolt, manifest_dir)

    baseline_json = output_dir / "execute-unmodified.json"
    candidate_json = output_dir / "execute-bolt.json"
    for target_bin, out_json in ((eval_unmodified, baseline_json), (eval_bolt, candidate_json)):
        cmd = [
            sys.executable,
            str(BASH_COMPARE),
            str(target_bin),
            "--manifest-dir",
            str(manifest_dir),
            "--runs",
            str(args.compare_runs),
            "--warmup",
            str(args.warmup),
            "--json-out",
            str(out_json),
        ]
        for scenario in compare_scenarios:
            cmd.extend(["--only", scenario])
        _run_checked(cmd)

    paired_json = output_dir / "bolt-paired-latency.json"
    _run_checked(
        [
            sys.executable,
            str(COMPARE_LATENCY),
            "--baseline",
            str(eval_unmodified),
            "--candidate",
            str(eval_bolt),
            "--baseline-label",
            args.baseline_label,
            "--candidate-label",
            args.candidate_label,
            "--manifest-dir",
            str(manifest_dir),
            "--runs",
            str(args.compare_runs),
            "--warmup",
            str(args.warmup),
            "--json-out",
            str(paired_json),
        ]
    )

    baseline_lat, baseline_size = extract_single_report(load_json_file(baseline_json))
    candidate_lat, candidate_size = extract_single_report(load_json_file(candidate_json))
    paired_deltas: dict[str, float] | None = None
    if paired_json.is_file():
        _, _, paired_deltas = extract_paired_report(load_json_file(paired_json))

    baseline_sections = read_section_sizes(eval_unmodified, size_binary=tools.get("size"))
    candidate_sections = read_section_sizes(eval_bolt, size_binary=tools.get("size"))
    perf_counters = {
        args.baseline_label: collect_perf_stat(perf_bin, eval_unmodified, manifest_dir),
        args.candidate_label: collect_perf_stat(perf_bin, eval_bolt, manifest_dir),
    }

    report = evaluate_pair(
        baseline_lat,
        candidate_lat,
        baseline_size if baseline_size is not None else eval_unmodified.stat().st_size,
        candidate_size if candidate_size is not None else eval_bolt.stat().st_size,
        min_speedup_pct=args.min_speedup_pct,
        max_size_growth_pct=args.max_size_growth_pct,
        baseline_label=args.baseline_label,
        candidate_label=args.candidate_label,
        baseline_sections=baseline_sections,
        candidate_sections=candidate_sections,
        paired_deltas_pct=paired_deltas,
        perf_counters=perf_counters,
        metadata={
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "use_lbr": use_lbr,
            "stripped_for_eval": bool(args.strip and tools.get("strip")),
            "tools": tools,
        },
    )

    json_out = args.json_out or (output_dir / "bolt-decision.json")
    _write_outputs(report, json_out, args.summary_out)
    print(render_markdown_summary(report), end="")
    if args.require_adopt and report["decision"] != "adopt":
        return 1
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    subparsers = parser.add_subparsers(dest="command", required=True)

    probe = subparsers.add_parser("probe", help="Detect BOLT and perf tool availability")
    probe.add_argument("--json-out", type=Path)
    probe.set_defaults(func=_cmd_probe)

    evaluate = subparsers.add_parser(
        "evaluate",
        help="Evaluate baseline-vs-candidate latency and size JSON reports",
    )
    evaluate.add_argument("--baseline-json", required=True, type=Path)
    evaluate.add_argument("--candidate-json", required=True, type=Path)
    evaluate.add_argument("--paired-json", type=Path)
    evaluate.add_argument("--baseline-binary", type=Path)
    evaluate.add_argument("--candidate-binary", type=Path)
    evaluate.add_argument("--baseline-size", type=int)
    evaluate.add_argument("--candidate-size", type=int)
    evaluate.add_argument("--baseline-label", default="unmodified")
    evaluate.add_argument("--candidate-label", default="bolt")
    evaluate.add_argument("--min-speedup-pct", type=float, default=DEFAULT_MIN_SPEEDUP_PCT)
    evaluate.add_argument("--max-size-growth-pct", type=float, default=DEFAULT_MAX_SIZE_GROWTH_PCT)
    evaluate.add_argument("--json-out", type=Path)
    evaluate.add_argument("--summary-out", type=Path)
    evaluate.add_argument("--require-adopt", action="store_true")
    evaluate.set_defaults(func=_cmd_evaluate)

    run = subparsers.add_parser(
        "run",
        help="Collect perf profile, reorder with llvm-bolt, compare, and decide",
    )
    run.add_argument("--binary", required=True, type=Path)
    run.add_argument("--output-dir", required=True, type=Path)
    run.add_argument("--manifest-dir", type=Path, default=Path("manifests"))
    run.add_argument("--baseline-label", default="unmodified")
    run.add_argument("--candidate-label", default="bolt")
    run.add_argument("--training-runs", type=int, default=5)
    run.add_argument("--compare-runs", type=int, default=7)
    run.add_argument("--warmup", type=int, default=1)
    run.add_argument("--only-training", dest="training_scenarios", action="append")
    run.add_argument("--only-compare", dest="compare_scenarios", action="append")
    run.add_argument("--min-speedup-pct", type=float, default=DEFAULT_MIN_SPEEDUP_PCT)
    run.add_argument("--max-size-growth-pct", type=float, default=DEFAULT_MAX_SIZE_GROWTH_PCT)
    run.add_argument("--strip", dest="strip", action="store_true", default=True)
    run.add_argument("--no-strip", dest="strip", action="store_false")
    run.add_argument("--json-out", type=Path)
    run.add_argument("--summary-out", type=Path)
    run.add_argument("--allow-missing-tools", action="store_true")
    run.add_argument("--require-adopt", action="store_true")
    run.set_defaults(func=_cmd_run)

    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    sys.exit(main())
