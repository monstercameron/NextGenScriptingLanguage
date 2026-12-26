#!/usr/bin/env python3
"""Benchmark the hot paths of `execute run` and check them against per-benchmark budgets.

Each benchmark writes its own program into a temporary directory and runs it through
`execute run`. The script reports the median and 95th-percentile wall time and, on
POSIX, the peak resident set size of each run. A checkpointed benchmark gets a fresh
checkpoint directory on every run, so no run resumes another run's journal.

The budget file holds `<name>_median_ms` and `<name>_max_rss_kb` (plus optional
`<name>_p95_ms`, `<name>_max_threads`, and
`parallel_native_idle_group_max_wakeups_per_sec`). A null or missing budget reports
the value without enforcing it. Benchmarks that need a POSIX tool are marked as such
and skipped elsewhere.

Deterministic offline modes require no built binary:
  --check-report REPORT.json --budget BUDGET.json
      Verify a saved benchmark report against latency (ms/us), RSS (KiB),
      thread-count, and idle wakeup budgets.
  --check-element-log ELEMENTS.jsonl --budget BUDGET.json
      Verify a Wave 11 #542 checkpoint element log against byte size,
      bytes-per-element, and legacy full-state compression ratio budgets.
  --compare BASELINE.json CANDIDATE.json --tolerance PCT [--budget BUDGET.json]
      Compare two saved benchmark reports and fail when latency, RSS, threads,
      or idle wakeup rate regress by more than PCT percent.

Structured JSON output conforms to `protocol: "execute.bench-budget/1"`.
Exit codes: 0 pass, 1 regression or budget breach, 2 invalid input.
Python 3.9+, standard library only.
"""
from __future__ import annotations

import argparse
import json
import math
import os
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_latency import percentile, run_once  # noqa: E402

PROTOCOL = "execute.bench-budget/1"
EXIT_OK = 0
EXIT_BREACH = 1
EXIT_INVALID = 2
REGRESSION_EPS = 1e-12
DEFAULT_TOLERANCE_PCT = 0.0

PIPE_1MB_BYTES = 1048576
PARALLEL_ITEMS = 32
PARALLEL_LIMIT = 8
PARALLEL_EACH_ITEMS = 10000
PARALLEL_EACH_LIMIT = 64
FOR_EACH_ITEMS = 10000
FOR_EACH_200_ELEMENTS = 200

ELEMENT_LOG_BUDGET_KEY = "for_each_200_elements_log_max_bytes"
ELEMENT_LOG_PER_ELEMENT_KEY = "for_each_200_elements_log_max_bytes_per_element"
ELEMENT_LOG_MIN_REDUCTION_KEY = "for_each_200_elements_log_min_reduction_ratio"
PIPE_1MB_MIN_MIB_PER_SEC_KEY = "pipe_1mb_min_mib_per_sec"

EFFICIENCY_GATE_KEYS = (
    "startup_median_ms",
    "startup_max_rss_kb",
    "startup_vs_bash_max_ratio",
    "one_command_vs_bash_max_ratio",
    "pipeline_5_vs_bash_max_ratio",
    "json_vs_bash_max_ratio",
    "json_roundtrip_100_median_ms",
    "json_roundtrip_100_max_rss_kb",
    "pipe_1mb_min_mib_per_sec",
    "pipe_100mb_vs_bash_max_ratio",
    ELEMENT_LOG_BUDGET_KEY,
    ELEMENT_LOG_PER_ELEMENT_KEY,
    ELEMENT_LOG_MIN_REDUCTION_KEY,
)


def execute_command(binary, program, manifests):
    command = [str(binary), "run", str(program)]
    if manifests:
        command.extend(["--manifest-dir", str(manifests)])
    return command


def ten_step_pipeline():
    stages = ['run "printf" with arguments ["x"]'] + ['pipe to "cat"'] * 9
    return "\n".join(stages) + "\n", False


def for_each_10000(checkpointed):
    items = ", ".join(f'"{n}"' for n in range(FOR_EACH_ITEMS))
    body = f"for each item in [{items}]\n  run text.upper with text item\n"
    return body, checkpointed


def applet_100():
    return 'repeat 100 times\n  run text.trim_final_lf with text "x"\n', False


def pipe_1mb():
    source = (
        f'run "head" with arguments ["-c", "{PIPE_1MB_BYTES}", "/dev/zero"]\n'
        'pipe to "cat"\n'
    )
    return source, False


def parallel_limit_8():
    items = ", ".join(f'"{n}"' for n in range(PARALLEL_ITEMS))
    body = (
        f"parallel for each item in [{items}] at most {PARALLEL_LIMIT} as results\n"
        "  run text.trim_final_lf with text item\n"
    )
    return body, False


def parallel_each_10000():
    items = ", ".join(f'"{n}"' for n in range(PARALLEL_EACH_ITEMS))
    body = (
        f"parallel for each item in [{items}] at most {PARALLEL_EACH_LIMIT} as results\n"
        "  run text.trim_final_lf with text item\n"
    )
    return body, False


def for_each_200_element_log_program():
    """Return the Wave 11 #542 200-element checkpoint write-amplification program."""
    lines = ['use value "before" as mutable']
    for i in range(20):
        lines.append(f'use value "unchanged-binding-payload-{i:02d}" as b{i:02d}')
    items = [f'"i{i}"' for i in range(FOR_EACH_200_ELEMENTS)] + ['"STOP"']
    lines.append(f"for each item in [{', '.join(items)}]")
    lines.append('  if item is "i100"')
    lines.append('    use value "after" as mutable')
    lines.append('  if item is "STOP"')
    lines.append('    read "stop-flag.txt"')
    lines.append("  use value item")
    lines.append("use value mutable")
    lines.append("then encode mutable as json")
    return "\n".join(lines) + "\n", True


def efficiency_gate_summary(budget: dict[str, Any]) -> dict[str, Any]:
    """Summarize which #254 runtime-efficiency gates are enforced by budget."""
    configured = [key for key in EFFICIENCY_GATE_KEYS if budget.get(key) is not None]
    missing = [key for key in EFFICIENCY_GATE_KEYS if budget.get(key) is None]
    return {
        "configured": configured,
        "missing": missing,
        "complete": not missing,
    }


# name, program builder, needs a POSIX tool, description
BENCHMARKS = [
    ("ten_step_pipeline", ten_step_pipeline, True, "one pipeline of ten native stages"),
    ("for_each_10000", lambda: for_each_10000(False), False, "10,000-element for each, no checkpoint"),
    ("for_each_10000_checkpoint", lambda: for_each_10000(True), False, "10,000-element for each, with checkpoints"),
    ("applet_100", applet_100, False, "100 in-process applet calls"),
    ("pipe_1mb", pipe_1mb, True, "1 MiB through one pipe"),
    ("parallel_limit_8", parallel_limit_8, False, "32 parallel elements at limit 8"),
    ("parallel_each_10000", parallel_each_10000, False, "10,000 in-process parallel elements at limit 64"),
]

BENCHMARK_DESCRIPTIONS = {name: desc for name, _, _, desc in BENCHMARKS}


def _is_finite_number(value: Any) -> bool:
    return (
        not isinstance(value, bool)
        and isinstance(value, (int, float))
        and math.isfinite(value)
    )


def _require_non_negative(value: Any, label: str) -> float:
    if not _is_finite_number(value) or value < 0:
        raise ValueError(f"{label} must be a non-negative finite number, got {value!r}")
    return float(value)


def _require_positive(value: Any, label: str) -> float:
    if not _is_finite_number(value) or value <= 0:
        raise ValueError(f"{label} must be a positive finite number, got {value!r}")
    return float(value)


def _read_json_object(path: Path, kind: str) -> dict[str, Any]:
    if not path.is_file():
        raise ValueError(f"{kind} file {path} does not exist")
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError(f"could not read {kind} file {path}: {error}") from error
    try:
        data = json.loads(raw)
    except ValueError as error:
        raise ValueError(f"invalid JSON in {kind} file {path}: {error}") from error
    if not isinstance(data, dict):
        raise ValueError(f"{kind} file {path} must contain a JSON object")
    return data


def validate_budget(budget: Any, source: str = "budget") -> dict[str, Any]:
    """Validate a budget mapping.

    Every key other than ``note`` must be ``null`` (reported, not enforced) or
    a positive finite number (booleans are rejected).
    """
    if not isinstance(budget, dict):
        raise ValueError(f"{source} must be a JSON object")
    validated: dict[str, Any] = {}
    for key, value in budget.items():
        if not isinstance(key, str) or not key:
            raise ValueError(f"{source}: budget keys must be non-empty strings")
        if key == "note":
            if value is not None and not isinstance(value, str):
                raise ValueError(f"{source}: 'note' must be a string")
            validated[key] = value
            continue
        if value is None:
            validated[key] = None
            continue
        validated[key] = _require_positive(value, f"{source}[{key!r}]")
    return validated


def load_budget(path: Path) -> dict[str, Any]:
    return validate_budget(_read_json_object(path, "budget"), source=str(path))


def _normalize_latency_pair(
    entry: dict[str, Any], ms_key: str, us_key: str, context: str
) -> tuple[float | None, float | None]:
    has_ms = ms_key in entry and entry[ms_key] is not None
    has_us = us_key in entry and entry[us_key] is not None
    if not has_ms and not has_us:
        return None, None
    ms_val = _require_non_negative(entry[ms_key], f"{context}.{ms_key}") if has_ms else None
    us_val = _require_non_negative(entry[us_key], f"{context}.{us_key}") if has_us else None
    if ms_val is not None and us_val is not None:
        expected_ms = us_val / 1000.0
        if abs(ms_val - expected_ms) > max(1e-6, abs(ms_val) * 1e-3):
            raise ValueError(
                f"{context}: conflicting {ms_key}={ms_val} and {us_key}={us_val}"
            )
    elif ms_val is not None:
        us_val = ms_val * 1000.0
    else:
        ms_val = us_val / 1000.0
    return ms_val, us_val


def normalize_report(data: Any, source: str = "report") -> dict[str, Any]:
    """Validate and normalize a benchmark report dictionary.

    Accepts either ``benchmarks`` (this tool's ``execute.bench-budget/1`` format)
    or ``results`` (matching ``check_latency.py`` output). Latency metrics may be
    supplied in milliseconds (``median_ms``/``p95_ms``) or microseconds
    (``median_us``/``p95_us``).
    """
    if not isinstance(data, dict):
        raise ValueError(f"{source} must be a JSON object")
    if "protocol" in data and data["protocol"] is not None:
        if data["protocol"] != PROTOCOL:
            raise ValueError(
                f"{source}: unsupported protocol {data['protocol']!r} (expected {PROTOCOL!r})"
            )

    if "benchmarks" in data:
        raw_benchmarks = data["benchmarks"]
    elif "results" in data:
        raw_benchmarks = data["results"]
    else:
        raise ValueError(f"{source} must contain a 'benchmarks' or 'results' object")

    if not isinstance(raw_benchmarks, dict):
        raise ValueError(f"{source}: 'benchmarks' must be a JSON object")

    benchmarks: dict[str, dict[str, Any]] = {}
    for name, entry in raw_benchmarks.items():
        if not isinstance(name, str) or not name:
            raise ValueError(f"{source}: benchmark names must be non-empty strings")
        if not isinstance(entry, dict):
            raise ValueError(f"{source}.benchmarks[{name!r}] must be a JSON object")
        ctx = f"{source}.benchmarks[{name!r}]"
        median_ms, median_us = _normalize_latency_pair(entry, "median_ms", "median_us", ctx)
        p95_ms, p95_us = _normalize_latency_pair(entry, "p95_ms", "p95_us", ctx)
        if median_ms is None and p95_ms is None:
            raise ValueError(f"{ctx} must specify median_ms/median_us or p95_ms/p95_us")
        max_rss_kb = None
        if "max_rss_kb" in entry and entry["max_rss_kb"] is not None:
            max_rss_kb = _require_non_negative(entry["max_rss_kb"], f"{ctx}.max_rss_kb")
        runs = None
        if "runs" in entry and entry["runs"] is not None:
            if isinstance(entry["runs"], bool) or not isinstance(entry["runs"], int) or entry["runs"] < 1:
                raise ValueError(f"{ctx}.runs must be a positive integer, got {entry['runs']!r}")
            runs = entry["runs"]
        max_threads = None
        if "max_threads" in entry and entry["max_threads"] is not None:
            if (
                isinstance(entry["max_threads"], bool)
                or not isinstance(entry["max_threads"], (int, float))
                or not math.isfinite(entry["max_threads"])
                or entry["max_threads"] <= 0
            ):
                raise ValueError(
                    f"{ctx}.max_threads must be a positive number, got {entry['max_threads']!r}"
                )
            max_threads = int(entry["max_threads"]) if float(entry["max_threads"]).is_integer() else float(entry["max_threads"])
        normalized: dict[str, Any] = {
            "median_ms": median_ms,
            "median_us": median_us,
            "p95_ms": p95_ms,
            "p95_us": p95_us,
            "max_rss_kb": max_rss_kb,
            "runs": runs,
        }
        if max_threads is not None:
            normalized["max_threads"] = max_threads
        benchmarks[name] = normalized

    idle_group = None
    if "parallel_native_idle_group" in data and data["parallel_native_idle_group"] is not None:
        raw_idle = data["parallel_native_idle_group"]
        if not isinstance(raw_idle, dict):
            raise ValueError(f"{source}.parallel_native_idle_group must be a JSON object")
        wake_rate = _require_non_negative(
            raw_idle.get("wake_rate_per_sec"),
            f"{source}.parallel_native_idle_group.wake_rate_per_sec",
        )
        wake_count = None
        if "wake_count" in raw_idle and raw_idle["wake_count"] is not None:
            wake_count = _require_non_negative(
                raw_idle["wake_count"],
                f"{source}.parallel_native_idle_group.wake_count",
            )
        elapsed_s = None
        if "elapsed_s" in raw_idle and raw_idle["elapsed_s"] is not None:
            elapsed_s = _require_positive(
                raw_idle["elapsed_s"],
                f"{source}.parallel_native_idle_group.elapsed_s",
            )
        idle_group = {
            "wake_rate_per_sec": wake_rate,
            "wake_count": wake_count,
            "elapsed_s": elapsed_s,
        }

    element_log = None
    if "element_log" in data and data["element_log"] is not None:
        raw_log = data["element_log"]
        if not isinstance(raw_log, dict):
            raise ValueError(f"{source}.element_log must be a JSON object")
        ctx = f"{source}.element_log"
        log_bytes = _require_non_negative(raw_log.get("bytes"), f"{ctx}.bytes")
        commits = None
        if "commits" in raw_log and raw_log["commits"] is not None:
            if (
                isinstance(raw_log["commits"], bool)
                or not isinstance(raw_log["commits"], int)
                or raw_log["commits"] < 1
            ):
                raise ValueError(f"{ctx}.commits must be a positive integer, got {raw_log['commits']!r}")
            commits = raw_log["commits"]
        estimated_legacy = None
        if "estimated_legacy_bytes" in raw_log and raw_log["estimated_legacy_bytes"] is not None:
            estimated_legacy = _require_non_negative(
                raw_log["estimated_legacy_bytes"], f"{ctx}.estimated_legacy_bytes"
            )
        reduction_ratio = None
        if "reduction_ratio" in raw_log and raw_log["reduction_ratio"] is not None:
            reduction_ratio = _require_non_negative(
                raw_log["reduction_ratio"], f"{ctx}.reduction_ratio"
            )
        elif estimated_legacy is not None and log_bytes > 0:
            reduction_ratio = estimated_legacy / log_bytes
        bytes_per_element = None
        if "bytes_per_element" in raw_log and raw_log["bytes_per_element"] is not None:
            bytes_per_element = _require_non_negative(
                raw_log["bytes_per_element"], f"{ctx}.bytes_per_element"
            )
        elif commits is not None:
            bytes_per_element = log_bytes / commits
        element_log = {
            "bytes": log_bytes,
            "commits": commits,
            "bytes_per_element": bytes_per_element,
            "estimated_legacy_bytes": estimated_legacy,
            "reduction_ratio": reduction_ratio,
        }

    if not benchmarks and idle_group is None and element_log is None:
        raise ValueError(f"{source} contains no benchmark entries")

    result: dict[str, Any] = {
        "protocol": PROTOCOL,
        "benchmarks": benchmarks,
    }
    if idle_group is not None:
        result["parallel_native_idle_group"] = idle_group
    if element_log is not None:
        result["element_log"] = element_log
    if isinstance(data.get("metadata"), dict):
        result["metadata"] = data["metadata"]
    return result


def load_report(path: Path) -> dict[str, Any]:
    return normalize_report(_read_json_object(path, "report"), source=str(path))


def _budget_metric_limit(budget: dict[str, Any], name: str, metric: str) -> float | None:
    if metric == "median_ms":
        if budget.get(f"{name}_median_ms") is not None:
            return float(budget[f"{name}_median_ms"])
        if budget.get(f"{name}_median_us") is not None:
            return float(budget[f"{name}_median_us"]) / 1000.0
        return None
    if metric == "p95_ms":
        if budget.get(f"{name}_p95_ms") is not None:
            return float(budget[f"{name}_p95_ms"])
        if budget.get(f"{name}_p95_us") is not None:
            return float(budget[f"{name}_p95_us"]) / 1000.0
        return None
    value = budget.get(f"{name}_{metric}")
    return None if value is None else float(value)


def _check_entry(
    benchmark: str,
    metric: str,
    unit: str,
    value: float | None,
    limit: float | None,
    *,
    effective_limit: float | None = None,
    message: str | None = None,
) -> dict[str, Any]:
    if value is None:
        status = "skipped"
    elif limit is None:
        status = "unbounded"
    else:
        bound = limit if effective_limit is None else effective_limit
        status = "pass" if value <= bound + REGRESSION_EPS else "fail"
    entry: dict[str, Any] = {
        "benchmark": benchmark,
        "metric": metric,
        "unit": unit,
        "value": value,
        "limit": limit,
        "status": status,
    }
    if effective_limit is not None and effective_limit != limit:
        entry["effective_limit"] = effective_limit
    if metric in ("median_ms", "p95_ms"):
        entry["value_us"] = None if value is None else value * 1000.0
        entry["limit_us"] = None if limit is None else limit * 1000.0
    if message:
        entry["message"] = message
    return entry


def evaluate_element_log_metrics(
    log_path: Path,
    *,
    expected_commits: int | None = None,
) -> dict[str, Any]:
    """Inspect a Wave 11 #542 ``elements.jsonl`` log and compute size metrics."""
    if not log_path.is_file():
        raise ValueError(f"element log file {log_path} does not exist")
    try:
        raw_bytes = log_path.read_bytes()
    except OSError as error:
        raise ValueError(f"could not read element log file {log_path}: {error}") from error
    actual_bytes = float(len(raw_bytes))
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError as error:
        raise ValueError(f"element log file {log_path} is not valid UTF-8: {error}") from error

    baseline_line_bytes: int | None = None
    commit_count = 0
    for line_number, line in enumerate(text.splitlines(), start=1):
        if not line.strip():
            continue
        try:
            record = json.loads(line)
        except ValueError as error:
            raise ValueError(
                f"invalid JSON in element log {log_path} line {line_number}: {error}"
            ) from error
        if not isinstance(record, dict):
            raise ValueError(f"element log {log_path} line {line_number} must be a JSON object")
        if record.get("kind") == "commit":
            commit_count += 1
            if baseline_line_bytes is None:
                compact = json.dumps(record, separators=(",", ":"), ensure_ascii=False)
                baseline_line_bytes = len(compact.encode("utf-8")) + 1

    if expected_commits is not None and commit_count != expected_commits:
        raise ValueError(
            f"element log {log_path} has {commit_count} commits, expected {expected_commits}"
        )
    estimated_legacy = (
        float(baseline_line_bytes * commit_count)
        if baseline_line_bytes is not None and commit_count > 0
        else None
    )
    bytes_per_element = (actual_bytes / commit_count) if commit_count > 0 else None
    reduction_ratio = (
        (estimated_legacy / actual_bytes)
        if estimated_legacy is not None and actual_bytes > 0
        else None
    )
    return {
        "bytes": actual_bytes,
        "commits": commit_count if commit_count > 0 else None,
        "bytes_per_element": bytes_per_element,
        "estimated_legacy_bytes": estimated_legacy,
        "reduction_ratio": reduction_ratio,
    }


def _check_min_entry(
    benchmark: str,
    metric: str,
    unit: str,
    value: float | None,
    minimum: float | None,
) -> dict[str, Any]:
    if value is None:
        status = "skipped"
    elif minimum is None:
        status = "unbounded"
    else:
        status = "pass" if value + REGRESSION_EPS >= minimum else "fail"
    return {
        "benchmark": benchmark,
        "metric": metric,
        "unit": unit,
        "value": value,
        "limit": minimum,
        "status": status,
    }


def evaluate_budget(
    report: dict[str, Any],
    budget: dict[str, Any],
    *,
    mode: str = "check-report",
    budget_source: str | None = None,
    report_source: str | None = None,
    paired_comparison: dict[str, Any] | None = None,
    extra_failures: list[str] | None = None,
) -> dict[str, Any]:
    """Evaluate a normalized benchmark report against a validated budget dict."""
    checks: list[dict[str, Any]] = []
    failures: list[str] = list(extra_failures or [])

    for name, measured in report["benchmarks"].items():
        if measured.get("median_ms") is not None:
            limit = _budget_metric_limit(budget, name, "median_ms")
            entry = _check_entry(name, "median_ms", "ms", measured["median_ms"], limit)
            checks.append(entry)
            if entry["status"] == "fail":
                failures.append(
                    f"{name} median {measured['median_ms']:.3f} ms ({measured['median_ms'] * 1000.0:.1f} us) "
                    f"exceeds {limit} ms"
                )
            if name == "pipe_1mb" and measured["median_ms"] > 0:
                min_mib_s = budget.get(PIPE_1MB_MIN_MIB_PER_SEC_KEY)
                if min_mib_s is not None:
                    throughput = 1.0 / (measured["median_ms"] / 1000.0)
                    tp_entry = _check_min_entry(
                        name,
                        "min_mib_per_sec",
                        "MiB/s",
                        throughput,
                        float(min_mib_s),
                    )
                    checks.append(tp_entry)
                    if tp_entry["status"] == "fail":
                        failures.append(
                            f"{name} throughput {throughput:.1f} MiB/s is below {float(min_mib_s):.1f} MiB/s"
                        )
        if measured.get("p95_ms") is not None:
            p95_limit = _budget_metric_limit(budget, name, "p95_ms")
            if p95_limit is not None:
                entry = _check_entry(name, "p95_ms", "ms", measured["p95_ms"], p95_limit)
                checks.append(entry)
                if entry["status"] == "fail":
                    failures.append(
                        f"{name} p95 {measured['p95_ms']:.3f} ms ({measured['p95_ms'] * 1000.0:.1f} us) "
                        f"exceeds {p95_limit} ms"
                    )
        rss_limit = _budget_metric_limit(budget, name, "max_rss_kb")
        rss_value = measured.get("max_rss_kb")
        if rss_value is not None or rss_limit is not None:
            entry = _check_entry(name, "max_rss_kb", "KiB", rss_value, rss_limit)
            checks.append(entry)
            if entry["status"] == "fail":
                failures.append(
                    f"{name} peak RSS {rss_value:.0f} KiB exceeds {rss_limit:.0f} KiB"
                )
        if "max_threads" in measured:
            thread_limit = _budget_metric_limit(budget, name, "max_threads")
            entry = _check_entry(name, "max_threads", "threads", measured["max_threads"], thread_limit)
            checks.append(entry)
            if entry["status"] == "fail":
                failures.append(
                    f"{name} peak threads {measured['max_threads']} exceeds {thread_limit:g}"
                )

    idle = report.get("parallel_native_idle_group")
    if idle is not None:
        wake_limit = budget.get("parallel_native_idle_group_max_wakeups_per_sec")
        wake_rate = idle["wake_rate_per_sec"]
        elapsed_s = idle.get("elapsed_s")
        # The two /proc snapshots bound the sample, so a scheduler timeout can
        # land at either edge. Allow one boundary switch when elapsed_s is known.
        boundary_tolerance = (1.0 / elapsed_s) if elapsed_s else 0.0
        effective_limit = (
            (float(wake_limit) + boundary_tolerance) if wake_limit is not None else None
        )
        entry = _check_entry(
            "parallel_native_idle_group",
            "wake_rate_per_sec",
            "wakeups/s",
            wake_rate,
            None if wake_limit is None else float(wake_limit),
            effective_limit=effective_limit,
        )
        checks.append(entry)
        if entry["status"] == "fail":
            suffix = " beyond one boundary switch" if boundary_tolerance > 0 else ""
            failures.append(
                f"parallel native idle group wake rate {wake_rate:.1f}/s "
                f"exceeds {wake_limit}/s{suffix}"
            )

    element_log = report.get("element_log")
    if element_log is not None:
        max_bytes = budget.get(ELEMENT_LOG_BUDGET_KEY)
        bytes_entry = _check_entry(
            "for_each_200_elements_log",
            "bytes",
            "bytes",
            element_log["bytes"],
            None if max_bytes is None else float(max_bytes),
        )
        checks.append(bytes_entry)
        if bytes_entry["status"] == "fail":
            failures.append(
                f"element log size {element_log['bytes']:.0f} bytes exceeds {float(max_bytes):.0f} bytes"
            )
        max_bpe = budget.get(ELEMENT_LOG_PER_ELEMENT_KEY)
        if element_log.get("bytes_per_element") is not None or max_bpe is not None:
            bpe_entry = _check_entry(
                "for_each_200_elements_log",
                "bytes_per_element",
                "bytes/el",
                element_log.get("bytes_per_element"),
                None if max_bpe is None else float(max_bpe),
            )
            checks.append(bpe_entry)
            if bpe_entry["status"] == "fail":
                failures.append(
                    f"element log bytes/element {element_log['bytes_per_element']:.1f} "
                    f"exceeds {float(max_bpe):.1f}"
                )
        min_ratio = budget.get(ELEMENT_LOG_MIN_REDUCTION_KEY)
        if element_log.get("reduction_ratio") is not None or min_ratio is not None:
            ratio_entry = _check_min_entry(
                "for_each_200_elements_log",
                "reduction_ratio",
                "x",
                element_log.get("reduction_ratio"),
                None if min_ratio is None else float(min_ratio),
            )
            checks.append(ratio_entry)
            if ratio_entry["status"] == "fail":
                failures.append(
                    f"element log reduction ratio {element_log['reduction_ratio']:.2f}x "
                    f"is below {float(min_ratio):.2f}x"
                )

    summary = {
        "total_checks": len(checks),
        "passed": sum(1 for c in checks if c["status"] == "pass"),
        "failed": sum(1 for c in checks if c["status"] == "fail"),
        "unbounded": sum(1 for c in checks if c["status"] == "unbounded"),
        "skipped": sum(1 for c in checks if c["status"] == "skipped"),
    }
    payload: dict[str, Any] = {
        "protocol": PROTOCOL,
        "mode": mode,
        "status": "fail" if failures else "pass",
        "summary": summary,
        "benchmarks": report["benchmarks"],
        "checks": checks,
        "failures": failures,
    }
    if idle is not None:
        payload["parallel_native_idle_group"] = idle
    if element_log is not None:
        payload["element_log"] = element_log
    if paired_comparison is not None:
        payload["paired_comparison"] = paired_comparison
    if budget_source is not None:
        payload["budget_source"] = budget_source
    if report_source is not None:
        payload["report_source"] = report_source
    return payload


def _compare_metric(
    benchmark: str,
    metric: str,
    unit: str,
    baseline_val: float,
    candidate_val: float,
    tolerance_pct: float,
) -> dict[str, Any]:
    delta = candidate_val - baseline_val
    if baseline_val > 0:
        pct_change: float | None = (delta / baseline_val) * 100.0
        max_allowed = baseline_val * (1.0 + tolerance_pct / 100.0)
        regressed = candidate_val > max_allowed + REGRESSION_EPS
    else:
        pct_change = 0.0 if candidate_val == 0 else None
        max_allowed = 0.0
        regressed = candidate_val > REGRESSION_EPS
    entry: dict[str, Any] = {
        "benchmark": benchmark,
        "metric": metric,
        "unit": unit,
        "baseline": baseline_val,
        "candidate": candidate_val,
        "delta": delta,
        "pct_change": pct_change,
        "max_allowed": max_allowed,
        "tolerance_pct": tolerance_pct,
        "status": "fail" if regressed else "pass",
    }
    if metric in ("median_ms", "p95_ms"):
        entry["baseline_us"] = baseline_val * 1000.0
        entry["candidate_us"] = candidate_val * 1000.0
        entry["delta_us"] = delta * 1000.0
    return entry


def compare_reports(
    baseline: dict[str, Any],
    candidate: dict[str, Any],
    tolerance_pct: float = DEFAULT_TOLERANCE_PCT,
    *,
    budget: dict[str, Any] | None = None,
    baseline_source: str | None = None,
    candidate_source: str | None = None,
    budget_source: str | None = None,
) -> dict[str, Any]:
    """Compare two normalized benchmark reports for latency/RSS/thread regressions."""
    tolerance = _require_non_negative(tolerance_pct, "tolerance")
    base_benches = baseline["benchmarks"]
    cand_benches = candidate["benchmarks"]
    common_names = [name for name in base_benches if name in cand_benches]
    missing_in_candidate = [name for name in base_benches if name not in cand_benches]
    missing_in_baseline = [name for name in cand_benches if name not in base_benches]

    base_idle = baseline.get("parallel_native_idle_group")
    cand_idle = candidate.get("parallel_native_idle_group")
    has_idle_pair = base_idle is not None and cand_idle is not None

    base_log = baseline.get("element_log")
    cand_log = candidate.get("element_log")
    has_log_pair = base_log is not None and cand_log is not None

    if not common_names and not has_idle_pair and not has_log_pair:
        raise ValueError("baseline and candidate reports share no common benchmarks")

    comparisons: list[dict[str, Any]] = []
    failures: list[str] = []

    metric_specs = (
        ("median_ms", "ms"),
        ("p95_ms", "ms"),
        ("max_rss_kb", "KiB"),
        ("max_threads", "threads"),
    )
    for name in common_names:
        b = base_benches[name]
        c = cand_benches[name]
        for metric, unit in metric_specs:
            b_val = b.get(metric)
            c_val = c.get(metric)
            if b_val is None or c_val is None:
                continue
            entry = _compare_metric(name, metric, unit, float(b_val), float(c_val), tolerance)
            comparisons.append(entry)
            if entry["status"] == "fail":
                if entry["pct_change"] is None:
                    pct_text = "from 0"
                else:
                    pct_text = f"{entry['pct_change']:+.2f}%"
                failures.append(
                    f"{name} {metric} regressed: {b_val:g} -> {c_val:g} {unit} "
                    f"({pct_text}, tolerance +{tolerance:g}%)"
                )

    if has_idle_pair:
        entry = _compare_metric(
            "parallel_native_idle_group",
            "wake_rate_per_sec",
            "wakeups/s",
            float(base_idle["wake_rate_per_sec"]),
            float(cand_idle["wake_rate_per_sec"]),
            tolerance,
        )
        comparisons.append(entry)
        if entry["status"] == "fail":
            pct_text = "from 0" if entry["pct_change"] is None else f"{entry['pct_change']:+.2f}%"
            failures.append(
                f"parallel_native_idle_group wake_rate_per_sec regressed: "
                f"{base_idle['wake_rate_per_sec']:g} -> {cand_idle['wake_rate_per_sec']:g} wakeups/s "
                f"({pct_text}, tolerance +{tolerance:g}%)"
            )

    if has_log_pair:
        for metric, unit in (("bytes", "bytes"), ("bytes_per_element", "bytes/el")):
            b_val = base_log.get(metric)
            c_val = cand_log.get(metric)
            if b_val is None or c_val is None:
                continue
            entry = _compare_metric(
                "for_each_200_elements_log",
                metric,
                unit,
                float(b_val),
                float(c_val),
                tolerance,
            )
            comparisons.append(entry)
            if entry["status"] == "fail":
                pct_text = "from 0" if entry["pct_change"] is None else f"{entry['pct_change']:+.2f}%"
                failures.append(
                    f"for_each_200_elements_log {metric} regressed: "
                    f"{b_val:g} -> {c_val:g} {unit} ({pct_text}, tolerance +{tolerance:g}%)"
                )

    if not comparisons:
        raise ValueError("baseline and candidate reports share no comparable metrics")

    budget_result = None
    if budget is not None:
        budget_result = evaluate_budget(
            candidate,
            budget,
            mode="compare",
            budget_source=budget_source,
            report_source=candidate_source,
        )
        failures.extend(budget_result["failures"])

    summary: dict[str, Any] = {
        "total_comparisons": len(comparisons),
        "passed": sum(1 for item in comparisons if item["status"] == "pass"),
        "failed": sum(1 for item in comparisons if item["status"] == "fail"),
        "missing_in_candidate": len(missing_in_candidate),
        "missing_in_baseline": len(missing_in_baseline),
    }
    if budget_result is not None:
        summary["budget_checks"] = budget_result["summary"]

    payload: dict[str, Any] = {
        "protocol": PROTOCOL,
        "mode": "compare",
        "status": "fail" if failures else "pass",
        "tolerance_pct": tolerance,
        "summary": summary,
        "comparisons": comparisons,
        "missing_in_candidate": missing_in_candidate,
        "missing_in_baseline": missing_in_baseline,
        "failures": failures,
    }
    if budget_result is not None:
        payload["budget_checks"] = budget_result["checks"]
    if baseline_source is not None:
        payload["baseline_source"] = baseline_source
    if candidate_source is not None:
        payload["candidate_source"] = candidate_source
    if budget_source is not None:
        payload["budget_source"] = budget_source
    return payload


def _fmt_metric(value: float | None, unit: str) -> str:
    if value is None:
        return "n/a"
    if unit == "ms":
        return f"{value:.3f} ms ({value * 1000.0:.1f} us)"
    if unit == "KiB":
        return f"{value:.0f} KiB"
    if unit == "threads":
        return f"{value:g}"
    if unit == "wakeups/s":
        return f"{value:.2f}/s"
    return f"{value:g} {unit}"


def render_json(payload: dict[str, Any]) -> str:
    return json.dumps(payload, indent=2, sort_keys=True) + "\n"


def render_markdown(payload: dict[str, Any]) -> str:
    mode = payload.get("mode", "check-report")
    status = str(payload.get("status", "unknown")).upper()
    lines = [
        "## Benchmark Budget Report",
        "",
        f"- **Protocol:** `{payload.get('protocol', PROTOCOL)}`",
        f"- **Mode:** `{mode}`",
        f"- **Status:** **{status}**",
    ]
    if mode == "compare":
        tolerance = payload.get("tolerance_pct", 0.0)
        summary = payload.get("summary", {})
        lines.append(f"- **Tolerance:** `+{tolerance:g}%`")
        lines.append(
            f"- **Comparisons:** {summary.get('passed', 0)} passed, "
            f"{summary.get('failed', 0)} failed / {summary.get('total_comparisons', 0)} total"
        )
        lines.extend([
            "",
            "| Benchmark | Metric | Baseline | Candidate | Delta | Change | Status |",
            "| --- | --- | ---: | ---: | ---: | ---: | --- |",
        ])
        for item in payload.get("comparisons", []):
            unit = item["unit"]
            delta_str = _fmt_metric(abs(item["delta"]), unit)
            sign = "+" if item["delta"] > 0 else ("-" if item["delta"] < 0 else "")
            if unit == "ms":
                delta_str = f"{sign}{abs(item['delta']):.3f} ms ({sign}{abs(item['delta']) * 1000.0:.1f} us)"
            elif unit == "KiB":
                delta_str = f"{sign}{abs(item['delta']):.0f} KiB"
            elif unit == "wakeups/s":
                delta_str = f"{sign}{abs(item['delta']):.2f}/s"
            else:
                delta_str = f"{sign}{abs(item['delta']):g}"
            pct = item.get("pct_change")
            pct_str = "n/a" if pct is None else f"{pct:+.2f}%"
            lines.append(
                f"| `{item['benchmark']}` | `{item['metric']}` | "
                f"{_fmt_metric(item['baseline'], unit)} | "
                f"{_fmt_metric(item['candidate'], unit)} | "
                f"{delta_str} | {pct_str} | {item['status'].upper()} |"
            )
        missing_cand = payload.get("missing_in_candidate") or []
        missing_base = payload.get("missing_in_baseline") or []
        if missing_cand:
            lines.append("")
            lines.append("Missing in candidate: " + ", ".join(f"`{n}`" for n in missing_cand))
        if missing_base:
            lines.append("")
            lines.append("Missing in baseline: " + ", ".join(f"`{n}`" for n in missing_base))
        budget_checks = payload.get("budget_checks")
        if budget_checks:
            lines.extend([
                "",
                "### Candidate Budget Checks",
                "",
                "| Benchmark | Metric | Value | Limit | Status |",
                "| --- | --- | ---: | ---: | --- |",
            ])
            for check in budget_checks:
                unit = check["unit"]
                lines.append(
                    f"| `{check['benchmark']}` | `{check['metric']}` | "
                    f"{_fmt_metric(check['value'], unit)} | "
                    f"{_fmt_metric(check['limit'], unit)} | "
                    f"{check['status'].upper()} |"
                )
    else:
        summary = payload.get("summary", {})
        lines.append(
            f"- **Checks:** {summary.get('passed', 0)} passed, "
            f"{summary.get('failed', 0)} failed, "
            f"{summary.get('unbounded', 0)} unbounded, "
            f"{summary.get('skipped', 0)} skipped"
        )
        lines.extend([
            "",
            "| Benchmark | Metric | Value | Limit | Status |",
            "| --- | --- | ---: | ---: | --- |",
        ])
        for check in payload.get("checks", []):
            unit = check["unit"]
            lines.append(
                f"| `{check['benchmark']}` | `{check['metric']}` | "
                f"{_fmt_metric(check['value'], unit)} | "
                f"{_fmt_metric(check['limit'], unit)} | "
                f"{check['status'].upper()} |"
            )

    failures = payload.get("failures") or []
    if failures:
        lines.extend(["", "### Failures", ""])
        for failure in failures:
            lines.append(f"- {failure}")
    return "\n".join(lines) + "\n"


def _render_text(payload: dict[str, Any]) -> str:
    mode = payload.get("mode", "check-report")
    lines: list[str] = []
    if mode == "compare":
        tolerance = payload.get("tolerance_pct", 0.0)
        lines.append(f"Benchmark regression comparison (tolerance +{tolerance:g}%):")
        for item in payload.get("comparisons", []):
            unit = item["unit"]
            pct = item.get("pct_change")
            pct_str = "from 0" if pct is None else f"{pct:+.2f}%"
            lines.append(
                f"  {item['benchmark']} {item['metric']}: "
                f"{_fmt_metric(item['baseline'], unit)} -> {_fmt_metric(item['candidate'], unit)} "
                f"({pct_str}) [{item['status'].upper()}]"
            )
        budget_checks = payload.get("budget_checks") or []
        if budget_checks:
            lines.append("Candidate budget checks:")
            for check in budget_checks:
                unit = check["unit"]
                lines.append(
                    f"  {check['benchmark']} {check['metric']}: "
                    f"{_fmt_metric(check['value'], unit)} vs {_fmt_metric(check['limit'], unit)} "
                    f"[{check['status'].upper()}]"
                )
    else:
        for name, measured in payload.get("benchmarks", {}).items():
            desc = BENCHMARK_DESCRIPTIONS.get(name, name)
            parts = []
            if measured.get("median_ms") is not None:
                parts.append(f"median {measured['median_ms']:.1f} ms")
            if measured.get("p95_ms") is not None:
                parts.append(f"p95 {measured['p95_ms']:.1f} ms")
            if measured.get("runs") is not None:
                parts.append(f"over {measured['runs']} runs")
            lines.append(f"{name}: {desc}: {', '.join(parts)}")
            if "max_threads" in measured:
                lines.append(f"  peak live process threads: {measured['max_threads']}")
            if measured.get("max_rss_kb") is None:
                lines.append("  peak RSS: not measured on this platform")
            else:
                lines.append(f"  peak RSS {measured['max_rss_kb']:.0f} KiB")
        for check in payload.get("checks", []):
            if check["status"] == "pass":
                lines.append(
                    f"  within budget: {check['benchmark']} {check['metric']} "
                    f"{_fmt_metric(check['value'], check['unit'])} <= "
                    f"{_fmt_metric(check['limit'], check['unit'])}"
                )
            elif check["status"] == "unbounded":
                lines.append(
                    f"  no {check['benchmark']}_{check['metric']} budget recorded; "
                    "reported, not enforced"
                )
        paired = payload.get("paired_comparison")
        if paired is not None:
            lines.append(
                f"parallel_each_10000 paired comparison: "
                f"baseline {paired['baseline_ms']:.1f} ms, "
                f"candidate {paired['candidate_ms']:.1f} ms"
            )
            if paired["status"] == "pass":
                lines.append("  candidate is at least 2x faster than the baseline")
        idle = payload.get("parallel_native_idle_group")
        if idle is not None:
            count_text = (
                f"{int(idle['wake_count'])}" if idle.get("wake_count") is not None else "n/a"
            )
            elapsed_text = (
                f"{idle['elapsed_s']:.1f} s" if idle.get("elapsed_s") is not None else "n/a"
            )
            lines.append(
                f"parallel native idle group: {count_text} voluntary process context switches "
                f"over {elapsed_text} ({idle['wake_rate_per_sec']:.1f}/s) across 64 slow native elements"
            )
    return "\n".join(lines) + ("\n" if lines else "")


def _emit_payload(payload: dict[str, Any], args: argparse.Namespace) -> None:
    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(render_json(payload), encoding="utf-8")
    if args.md_out is not None:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(render_markdown(payload), encoding="utf-8")
    if args.json:
        sys.stdout.write(render_json(payload))
    elif args.markdown:
        sys.stdout.write(render_markdown(payload))
    else:
        sys.stdout.write(_render_text(payload))
    for failure in payload.get("failures", []):
        print(f"error: {failure}", file=sys.stderr)


def measure(binary, manifests, source, checkpointed, runs, warmup, directory, name):
    program = Path(directory) / f"{name}.program"
    program.write_text(source, encoding="utf-8")
    checkpoints = []

    def arguments():
        base = execute_command(binary, program, manifests)
        if not checkpointed:
            return base
        fresh = Path(directory) / f"ck-{len(checkpoints)}"
        checkpoints.append(fresh)
        return base + ["--checkpoint", str(fresh)]

    for _ in range(warmup):
        run_once(arguments(), rss_command=arguments())
    samples, rss_values = [], []
    for _ in range(runs):
        elapsed, rss, returncode, message = run_once(arguments(), rss_command=arguments())
        if returncode != 0:
            raise RuntimeError(f"exit {returncode}: {message[:200]}")
        samples.append(elapsed)
        if rss is not None:
            rss_values.append(rss)
    return {
        "median_ms": statistics.median(samples),
        "p95_ms": percentile(samples, 0.95),
        "runs": len(samples),
        "max_rss_kb": max(rss_values) if rss_values else None,
    }


def peak_linux_threads(binary, manifests, source, directory, name, runs, warmup):
    """Sample a child process's live Linux thread count during this workload."""
    program = Path(directory) / f"{name}-threads.program"
    program.write_text(source, encoding="utf-8")
    command = execute_command(binary, program, manifests)
    peak = 0
    for _ in range(warmup + runs):
        with tempfile.TemporaryFile() as stderr:
            process = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=stderr)
            task_dir = Path(f"/proc/{process.pid}/task")
            while process.poll() is None:
                try:
                    peak = max(peak, len(os.listdir(task_dir)))
                except FileNotFoundError:
                    pass
                time.sleep(0.001)
            returncode = process.wait()
            if returncode != 0:
                stderr.seek(0)
                raise RuntimeError(
                    f"thread-count run exited {returncode}: "
                    f"{stderr.read().decode('utf-8', 'replace')[:200]}"
                )
    return peak


def voluntary_context_switches(pid):
    """Sum Linux voluntary context switches across every thread in a process."""
    total = 0
    for task in Path(f"/proc/{pid}/task").iterdir():
        try:
            status = (task / "status").read_text(encoding="ascii")
        except FileNotFoundError:
            continue
        for line in status.splitlines():
            if line.startswith("voluntary_ctxt_switches:"):
                total += int(line.split(":", 1)[1].strip())
                break
    return total


def measure_parallel_native_wake_rate(binary, manifests, directory):
    """Measure idle wakeups across one 64-element slow-native group on Linux."""
    worker = Path(directory) / "parallel-native-sleeper.sh"
    worker.write_text("#!/bin/sh\n: > \"$1\"\nexec sleep 30\n", encoding="utf-8")
    worker.chmod(0o755)
    markers = [Path(directory) / f"native-started-{index}" for index in range(64)]
    items = ", ".join(json.dumps(str(marker)) for marker in markers)
    source = (
        f"parallel for each marker in [{items}] at most 64 as results\n"
        f"  run {json.dumps(str(worker))} with arguments [marker]\n"
    )
    program = Path(directory) / "parallel-native-idle.program"
    program.write_text(source, encoding="utf-8")
    command = execute_command(binary, program, manifests)
    with tempfile.TemporaryFile() as stderr:
        process = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=stderr)
        try:
            startup_deadline = time.monotonic() + 15
            while not all(marker.exists() for marker in markers):
                if process.poll() is not None:
                    stderr.seek(0)
                    raise RuntimeError(
                        "native idle group exited before every element started: "
                        + stderr.read().decode("utf-8", "replace")[:200]
                    )
                if time.monotonic() >= startup_deadline:
                    raise RuntimeError("native idle group did not start all 64 elements")
                time.sleep(0.005)
            # A child writes its marker before the parent worker finishes
            # registering its observer and entering the steady-state poll.
            time.sleep(1.0)
            before = voluntary_context_switches(process.pid)
            started = time.perf_counter()
            sample_seconds = 10.0
            time.sleep(sample_seconds)
            elapsed = time.perf_counter() - started
            after = voluntary_context_switches(process.pid)
            process.send_signal(signal.SIGINT)
            returncode = process.wait(timeout=5)
            if returncode != 128 + signal.SIGINT:
                stderr.seek(0)
                raise RuntimeError(
                    f"native idle group cleanup exited {returncode}: "
                    f"{stderr.read().decode('utf-8', 'replace')[:200]}"
                )
            return (after - before) / elapsed, after - before, elapsed
        finally:
            if process.poll() is None:
                process.send_signal(signal.SIGINT)
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", nargs="?", type=Path, help="built execute binary (live mode)")
    parser.add_argument("budget", nargs="?", type=Path, help="budget JSON file (live mode)")
    parser.add_argument(
        "--check-report",
        type=Path,
        metavar="REPORT",
        help="validate a saved benchmark report JSON against --budget without running binaries",
    )
    parser.add_argument(
        "--check-element-log",
        type=Path,
        metavar="ELEMENTS_JSONL",
        help="validate a Wave 11 #542 checkpoint elements.jsonl file against --budget",
    )
    parser.add_argument(
        "--budget",
        dest="budget_file",
        type=Path,
        help="budget JSON file for --check-report or optional ceiling check in --compare",
    )
    parser.add_argument(
        "--compare",
        nargs=2,
        type=Path,
        metavar=("BASELINE", "CANDIDATE"),
        help="compare two saved benchmark reports for latency/RSS regressions",
    )
    parser.add_argument(
        "--tolerance",
        type=float,
        default=DEFAULT_TOLERANCE_PCT,
        metavar="PCT",
        help="allowed regression percentage in --compare mode (default: 0.0)",
    )
    parser.add_argument("--json", action="store_true", help="emit structured JSON report to stdout")
    parser.add_argument("--markdown", action="store_true", help="emit Markdown summary report to stdout")
    parser.add_argument("--json-out", type=Path, help="write structured JSON report to a file")
    parser.add_argument("--md-out", type=Path, help="write Markdown summary report to a file")
    parser.add_argument("--manifest-dir", type=Path, help="select an explicit manifest directory")
    parser.add_argument("--baseline-binary", type=Path)
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--warmup", type=int, default=1)
    return parser


def main(argv=None):
    parser = _build_parser()
    args = parser.parse_args(argv)

    if args.json and args.markdown:
        print("error: --json and --markdown are mutually exclusive on stdout", file=sys.stderr)
        return EXIT_INVALID
    if args.check_report is not None and args.compare is not None:
        print("error: --check-report and --compare cannot be used together", file=sys.stderr)
        return EXIT_INVALID
    if args.check_element_log is not None and (args.check_report is not None or args.compare is not None):
        print(
            "error: --check-element-log cannot be combined with --check-report or --compare",
            file=sys.stderr,
        )
        return EXIT_INVALID
    if not _is_finite_number(args.tolerance) or args.tolerance < 0:
        print("error: --tolerance must be a non-negative finite number", file=sys.stderr)
        return EXIT_INVALID

    if args.check_element_log is not None:
        budget_path = args.budget_file or args.budget
        if budget_path is None:
            print("error: --check-element-log requires --budget", file=sys.stderr)
            return EXIT_INVALID
        try:
            log_metrics = evaluate_element_log_metrics(args.check_element_log)
            budget = load_budget(budget_path)
            report = {
                "protocol": PROTOCOL,
                "benchmarks": {},
                "element_log": log_metrics,
            }
            payload = evaluate_budget(
                report,
                budget,
                mode="check-element-log",
                budget_source=str(budget_path),
                report_source=str(args.check_element_log),
            )
        except ValueError as error:
            print(f"error: {error}", file=sys.stderr)
            return EXIT_INVALID
        _emit_payload(payload, args)
        return EXIT_BREACH if payload["failures"] else EXIT_OK

    if args.check_report is not None:
        budget_path = args.budget_file or args.budget
        if budget_path is None:
            print("error: --check-report requires --budget", file=sys.stderr)
            return EXIT_INVALID
        try:
            report = load_report(args.check_report)
            budget = load_budget(budget_path)
            payload = evaluate_budget(
                report,
                budget,
                mode="check-report",
                budget_source=str(budget_path),
                report_source=str(args.check_report),
            )
        except ValueError as error:
            print(f"error: {error}", file=sys.stderr)
            return EXIT_INVALID
        _emit_payload(payload, args)
        return EXIT_BREACH if payload["failures"] else EXIT_OK

    if args.compare is not None:
        baseline_path, candidate_path = args.compare
        budget_path = args.budget_file or args.budget
        try:
            baseline = load_report(baseline_path)
            candidate = load_report(candidate_path)
            budget = load_budget(budget_path) if budget_path is not None else None
            payload = compare_reports(
                baseline,
                candidate,
                tolerance_pct=args.tolerance,
                budget=budget,
                baseline_source=str(baseline_path),
                candidate_source=str(candidate_path),
                budget_source=str(budget_path) if budget_path is not None else None,
            )
        except ValueError as error:
            print(f"error: {error}", file=sys.stderr)
            return EXIT_INVALID
        _emit_payload(payload, args)
        return EXIT_BREACH if payload["failures"] else EXIT_OK

    # Live execution mode
    budget_path = args.budget or args.budget_file
    if args.binary is None or budget_path is None:
        print("error: live mode requires binary and budget positional arguments", file=sys.stderr)
        return EXIT_INVALID
    if not args.binary.is_file():
        print(f"error: {args.binary} is not a built executable", file=sys.stderr)
        return EXIT_INVALID
    if args.baseline_binary is not None and not args.baseline_binary.is_file():
        print(f"error: {args.baseline_binary} is not a built baseline executable", file=sys.stderr)
        return EXIT_INVALID
    if args.runs < 1:
        print("error: --runs must be at least 1", file=sys.stderr)
        return EXIT_INVALID
    if args.warmup < 0:
        print("error: --warmup must be non-negative", file=sys.stderr)
        return EXIT_INVALID
    try:
        budget = load_budget(budget_path)
    except ValueError as error:
        print(f"error: {error}", file=sys.stderr)
        return EXIT_INVALID

    extra_failures: list[str] = []
    benchmarks_data: dict[str, dict[str, Any]] = {}
    paired_comparison = None
    idle_group = None
    parallel_candidate = None
    with tempfile.TemporaryDirectory(prefix="execute-bench-") as directory:
        for name, build, posix_only, description in BENCHMARKS:
            source, checkpointed = build()
            if posix_only and sys.platform == "win32":
                stream = sys.stderr if (args.json or args.markdown) else sys.stdout
                print(f"{name}: {description}: skipped, needs a POSIX tool", file=stream)
                continue
            try:
                result = measure(
                    args.binary,
                    args.manifest_dir,
                    source,
                    checkpointed,
                    args.runs,
                    args.warmup,
                    directory,
                    name,
                )
            except RuntimeError as error:
                print(f"{name}: {description}: failed: {error}", file=sys.stderr)
                extra_failures.append(f"{name} failed to run")
                continue
            if name == "parallel_each_10000" and sys.platform.startswith("linux"):
                try:
                    result["max_threads"] = peak_linux_threads(
                        args.binary,
                        args.manifest_dir,
                        source,
                        directory,
                        name,
                        args.runs,
                        args.warmup,
                    )
                except RuntimeError as error:
                    print(f"{name}: thread measurement failed: {error}", file=sys.stderr)
                    extra_failures.append(f"{name} thread measurement failed")
            result["median_us"] = result["median_ms"] * 1000.0
            result["p95_us"] = result["p95_ms"] * 1000.0
            benchmarks_data[name] = result
            if name == "parallel_each_10000":
                parallel_candidate = result
        if args.baseline_binary is not None:
            if parallel_candidate is None:
                extra_failures.append("parallel_each_10000 candidate result is missing")
            else:
                source, checkpointed = parallel_each_10000()
                try:
                    baseline = measure(
                        args.baseline_binary,
                        args.manifest_dir,
                        source,
                        checkpointed,
                        args.runs,
                        args.warmup,
                        directory,
                        "parallel_each_10000_baseline",
                    )
                except RuntimeError as error:
                    print(f"parallel_each_10000 baseline failed: {error}", file=sys.stderr)
                    extra_failures.append("parallel_each_10000 baseline failed to run")
                else:
                    candidate_ms = parallel_candidate["median_ms"]
                    baseline_ms = baseline["median_ms"]
                    passed = candidate_ms * 2 <= baseline_ms
                    paired_comparison = {
                        "benchmark": "parallel_each_10000",
                        "baseline_ms": baseline_ms,
                        "candidate_ms": candidate_ms,
                        "status": "pass" if passed else "fail",
                    }
                    if not passed:
                        extra_failures.append(
                            "parallel_each_10000 candidate did not improve at least 2x "
                            f"({baseline_ms:.1f} ms baseline, {candidate_ms:.1f} ms candidate)"
                        )
        if sys.platform.startswith("linux"):
            try:
                wake_rate, wake_count, wake_elapsed = measure_parallel_native_wake_rate(
                    args.binary,
                    args.manifest_dir,
                    directory,
                )
            except RuntimeError as error:
                print(f"parallel native wake-rate measurement failed: {error}", file=sys.stderr)
                extra_failures.append("parallel native wake-rate measurement failed")
            else:
                idle_group = {
                    "wake_rate_per_sec": wake_rate,
                    "wake_count": wake_count,
                    "elapsed_s": wake_elapsed,
                }

    report: dict[str, Any] = {
        "protocol": PROTOCOL,
        "benchmarks": benchmarks_data,
    }
    if idle_group is not None:
        report["parallel_native_idle_group"] = idle_group

    payload = evaluate_budget(
        report,
        budget,
        mode="run",
        budget_source=str(budget_path),
        paired_comparison=paired_comparison,
        extra_failures=extra_failures,
    )
    _emit_payload(payload, args)
    return EXIT_BREACH if payload["failures"] else EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
