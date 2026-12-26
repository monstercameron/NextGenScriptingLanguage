#!/usr/bin/env python3
"""Scale benchmark harness for GitHub issue #372.

Generates 100-, 300-, and 1,000-node persistent `.program` graphs, measures
idle CPU %, RSS (total and per-applet), event latency p50/p99, FD count and
leak deltas, startup/shutdown times, and evaluates pass/fail budgets as JSON.

This harness never invokes Cargo or compiles; pass a prebuilt `flow` binary
via `--flow-bin`, or use `--generate-only` / `--check-report`.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import platform
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable


SCHEMA_VERSION = 1
DEFAULT_SIZES = (100, 300, 1000)
DEFAULT_MAX_NODES_LIMIT = 64
VALID_TOPOLOGIES = ("timers", "pipeline")
VALID_POLICIES = ("lossless", "drop newest", "drop oldest", "latest")
IDENTIFIER_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_-]*$")

DEFAULT_BUDGETS: dict[str, float | int] = {
    "max_idle_cpu_percent": 5.0,
    "max_rss_total_bytes": 2 * 1024 * 1024 * 1024,
    "max_rss_per_applet_bytes": 2 * 1024 * 1024,
    "max_p50_latency_ms": 50.0,
    "max_p99_latency_ms": 250.0,
    "max_fd_per_applet": 4.0,
    "max_fd_leaked": 0,
    "max_child_processes_leaked": 0,
    "max_startup_ms": 5_000.0,
    "max_shutdown_ms": 2_000.0,
}


def _validate_identifier(value: str, label: str) -> str:
    if not IDENTIFIER_RE.match(value):
        raise ValueError(f"invalid {label} identifier: {value!r}")
    return value


def _validate_applet_name(value: str) -> str:
    parts = value.split(".")
    if not parts or any(not IDENTIFIER_RE.match(part) for part in parts):
        raise ValueError(f"invalid applet name: {value!r}")
    return value


def generate_timer_graph(
    node_count: int,
    interval_ms: int = 1000,
    name: str | None = None,
) -> str:
    """Generate a persistent timer fan-out `.program` graph with `node_count` nodes."""
    if node_count < 1:
        raise ValueError(f"node_count must be positive, got {node_count}")
    if interval_ms < 1:
        raise ValueError(f"interval_ms must be positive, got {interval_ms}")
    graph_name = _validate_identifier(name or f"scale_timers_{node_count}", "graph")
    lines = [f"graph {graph_name}"]
    for index in range(node_count):
        lines.append(f"  every {interval_ms} milliseconds as timer_{index:04d}")
    lines.append("end graph")
    return "\n".join(lines) + "\n"


def generate_pipeline_graph(
    node_count: int,
    interval_ms: int = 1000,
    sink_applet: str = "scale.sink",
    sink_input: str = "tick",
    capacity: int = 16,
    policy: str = "drop newest",
    name: str | None = None,
) -> str:
    """Generate a persistent timer -> applet pipeline `.program` graph.

    Pairs each timer source with a consumer node bound on `tick -> <sink_input>`.
    If `node_count` is odd, one trailing standalone timer brings the total node
    count to `node_count` exactly.
    """
    if node_count < 1:
        raise ValueError(f"node_count must be positive, got {node_count}")
    if interval_ms < 1:
        raise ValueError(f"interval_ms must be positive, got {interval_ms}")
    if capacity < 1:
        raise ValueError(f"capacity must be positive, got {capacity}")
    if policy not in VALID_POLICIES:
        raise ValueError(f"invalid policy {policy!r}; expected one of {VALID_POLICIES}")
    _validate_applet_name(sink_applet)
    _validate_identifier(sink_input, "sink input")
    graph_name = _validate_identifier(name or f"scale_pipeline_{node_count}", "graph")

    pairs = node_count // 2
    remainder = node_count % 2
    lines = [f"graph {graph_name}"]
    for index in range(pairs):
        lines.append(f"  every {interval_ms} milliseconds as timer_{index:04d}")
        lines.append(f"  run {sink_applet} as stage_{index:04d}")
        lines.append(
            f"  bind timer_{index:04d}.tick to stage_{index:04d}.{sink_input} "
            f"with capacity {capacity} {policy}"
        )
    if remainder:
        lines.append(f"  every {interval_ms} milliseconds as timer_{pairs:04d}")
    lines.append("end graph")
    return "\n".join(lines) + "\n"


def generate_graph(
    node_count: int,
    topology: str = "timers",
    interval_ms: int = 1000,
    sink_applet: str = "scale.sink",
    sink_input: str = "tick",
    capacity: int = 16,
    policy: str = "drop newest",
    name: str | None = None,
) -> str:
    if topology == "timers":
        return generate_timer_graph(node_count, interval_ms=interval_ms, name=name)
    if topology == "pipeline":
        return generate_pipeline_graph(
            node_count,
            interval_ms=interval_ms,
            sink_applet=sink_applet,
            sink_input=sink_input,
            capacity=capacity,
            policy=policy,
            name=name,
        )
    raise ValueError(f"invalid topology {topology!r}; expected one of {VALID_TOPOLOGIES}")


def write_graph_suite(
    output_dir: Path,
    sizes: tuple[int, ...] = DEFAULT_SIZES,
    topology: str = "timers",
    interval_ms: int = 1000,
    sink_applet: str = "scale.sink",
    sink_input: str = "tick",
    capacity: int = 16,
    policy: str = "drop newest",
) -> dict[int, Path]:
    """Write `.program` files for every requested graph size into `output_dir`."""
    output_dir.mkdir(parents=True, exist_ok=True)
    paths: dict[int, Path] = {}
    for size in sizes:
        source = generate_graph(
            size,
            topology=topology,
            interval_ms=interval_ms,
            sink_applet=sink_applet,
            sink_input=sink_input,
            capacity=capacity,
            policy=policy,
        )
        path = output_dir / f"scale_{topology}_{size}.program"
        path.write_text(source, encoding="utf-8")
        paths[size] = path
    return paths


def parse_proc_stat_cpu_jiffies(stat_text: str) -> int:
    """Return total user + system CPU jiffies from `/proc/<pid>/stat` contents."""
    close_paren = stat_text.rfind(")")
    if close_paren == -1:
        raise ValueError("malformed /proc/<pid>/stat: missing closing parenthesis")
    fields = stat_text[close_paren + 2 :].split()
    # After `(comm) `, state is index 0; utime is index 11, stime is index 12.
    if len(fields) < 13:
        raise ValueError(f"malformed /proc/<pid>/stat: expected >=13 fields, got {len(fields)}")
    utime = int(fields[11])
    stime = int(fields[12])
    return utime + stime


def parse_proc_status_vm_rss_bytes(status_text: str) -> int:
    """Return resident set size in bytes from `/proc/<pid>/status` contents."""
    for line in status_text.splitlines():
        if line.startswith("VmRSS:"):
            parts = line.split()
            if len(parts) < 2:
                raise ValueError(f"malformed VmRSS line: {line!r}")
            value = int(parts[1])
            unit = parts[2].lower() if len(parts) >= 3 else "kb"
            if unit in ("kb", "kib"):
                return value * 1024
            if unit in ("mb", "mib"):
                return value * 1024 * 1024
            if unit in ("b", "bytes"):
                return value
            raise ValueError(f"unsupported VmRSS unit: {unit!r}")
    raise ValueError("missing VmRSS field in /proc/<pid>/status")


def parse_proc_status_threads(status_text: str) -> int:
    """Return thread count from `/proc/<pid>/status` contents."""
    for line in status_text.splitlines():
        if line.startswith("Threads:"):
            parts = line.split()
            if len(parts) < 2:
                raise ValueError(f"malformed Threads line: {line!r}")
            return int(parts[1])
    raise ValueError("missing Threads field in /proc/<pid>/status")


def count_open_fds(fd_dir: Path) -> int:
    """Count open file descriptors in a procfs `fd/` directory."""
    try:
        return sum(1 for _ in fd_dir.iterdir())
    except FileNotFoundError:
        return 0


def list_child_pids(pid: int, proc_root: Path = Path("/proc")) -> list[int]:
    """List direct child PIDs of `pid` by inspecting procfs."""
    children_file = proc_root / str(pid) / "task" / str(pid) / "children"
    if children_file.exists():
        try:
            text = children_file.read_text(encoding="utf-8").strip()
            return [int(tok) for tok in text.split() if tok.isdigit()]
        except OSError:
            pass
    result: list[int] = []
    if not proc_root.exists():
        return result
    for entry in proc_root.iterdir():
        if not entry.name.isdigit():
            continue
        child_pid = int(entry.name)
        if child_pid == pid:
            continue
        try:
            stat_text = (entry / "stat").read_text(encoding="utf-8")
            close_paren = stat_text.rfind(")")
            if close_paren == -1:
                continue
            fields = stat_text[close_paren + 2 :].split()
            if len(fields) >= 2 and int(fields[1]) == pid:
                result.append(child_pid)
        except (OSError, ValueError):
            continue
    return result


def sample_process_metrics(pid: int, proc_root: Path = Path("/proc")) -> dict[str, int] | None:
    """Sample CPU jiffies, RSS bytes, thread count, and FD count for `pid`."""
    proc_dir = proc_root / str(pid)
    if not proc_dir.exists():
        return None
    try:
        stat_text = (proc_dir / "stat").read_text(encoding="utf-8")
        status_text = (proc_dir / "status").read_text(encoding="utf-8")
        return {
            "cpu_jiffies": parse_proc_stat_cpu_jiffies(stat_text),
            "rss_bytes": parse_proc_status_vm_rss_bytes(status_text),
            "threads": parse_proc_status_threads(status_text),
            "fd_count": count_open_fds(proc_dir / "fd"),
        }
    except (OSError, ValueError):
        return None


def compute_idle_cpu_percent(
    start_jiffies: int,
    end_jiffies: int,
    elapsed_s: float,
    clk_tck: int = 100,
) -> float:
    """Compute CPU utilization percent (100% = one full CPU core)."""
    if elapsed_s <= 0 or clk_tck <= 0:
        return 0.0
    delta_jiffies = max(0, end_jiffies - start_jiffies)
    cpu_seconds = delta_jiffies / float(clk_tck)
    return (cpu_seconds / elapsed_s) * 100.0


def percentile(values: list[float], p: float) -> float | None:
    """Linearly interpolated percentile `p` in `[0, 100]`, or `None` if empty."""
    if not values:
        return None
    if not 0.0 <= p <= 100.0:
        raise ValueError(f"percentile must be within [0, 100], got {p}")
    ordered = sorted(values)
    if len(ordered) == 1:
        return float(ordered[0])
    rank = (p / 100.0) * (len(ordered) - 1)
    low = math.floor(rank)
    high = math.ceil(rank)
    if low == high:
        return float(ordered[low])
    weight = rank - low
    return float(ordered[low] * (1.0 - weight) + ordered[high] * weight)


def summarize_latencies(latencies_ms: list[float]) -> dict[str, float | int | None]:
    """Summarize event latency samples in milliseconds."""
    if not latencies_ms:
        return {
            "sample_count": 0,
            "min_ms": None,
            "p50_ms": None,
            "p99_ms": None,
            "max_ms": None,
            "mean_ms": None,
        }
    return {
        "sample_count": len(latencies_ms),
        "min_ms": round(min(latencies_ms), 3),
        "p50_ms": round(percentile(latencies_ms, 50.0) or 0.0, 3),
        "p99_ms": round(percentile(latencies_ms, 99.0) or 0.0, 3),
        "max_ms": round(max(latencies_ms), 3),
        "mean_ms": round(sum(latencies_ms) / len(latencies_ms), 3),
    }


def evaluate_budgets(
    metrics: dict[str, Any],
    budgets: dict[str, float | int],
) -> dict[str, Any]:
    """Evaluate one size result against configured performance budgets."""
    if metrics.get("admission_blocked") or metrics.get("error"):
        return {
            "passed": False,
            "checks": {
                "admitted": {
                    "actual": False,
                    "limit": True,
                    "passed": False,
                }
            },
        }

    latency = metrics.get("event_latency_ms") or {}
    rss = metrics.get("rss") or {}
    fds = metrics.get("fds") or {}

    comparisons: list[tuple[str, float | int | None, float | int]] = [
        ("max_idle_cpu_percent", metrics.get("idle_cpu_percent"), budgets["max_idle_cpu_percent"]),
        ("max_rss_total_bytes", rss.get("peak_bytes"), budgets["max_rss_total_bytes"]),
        ("max_rss_per_applet_bytes", rss.get("per_applet_bytes"), budgets["max_rss_per_applet_bytes"]),
        ("max_p50_latency_ms", latency.get("p50_ms"), budgets["max_p50_latency_ms"]),
        ("max_p99_latency_ms", latency.get("p99_ms"), budgets["max_p99_latency_ms"]),
        ("max_fd_per_applet", fds.get("per_applet"), budgets["max_fd_per_applet"]),
        ("max_fd_leaked", fds.get("leaked"), budgets["max_fd_leaked"]),
        (
            "max_child_processes_leaked",
            metrics.get("child_processes_leaked"),
            budgets["max_child_processes_leaked"],
        ),
        ("max_startup_ms", metrics.get("startup_ms"), budgets["max_startup_ms"]),
        ("max_shutdown_ms", metrics.get("shutdown_ms"), budgets["max_shutdown_ms"]),
    ]

    checks: dict[str, dict[str, Any]] = {}
    all_passed = True
    for name, actual, limit in comparisons:
        if name not in budgets:
            continue
        if actual is None:
            # Missing latency samples when no events fired should not silently pass.
            passed = False
        else:
            passed = actual <= limit
        checks[name] = {"actual": actual, "limit": limit, "passed": passed}
        if not passed:
            all_passed = False

    return {"passed": all_passed, "checks": checks}


def _clock_ticks_per_second() -> int:
    try:
        ticks = os.sysconf("SC_CLK_TCK")
        if isinstance(ticks, int) and ticks > 0:
            return ticks
    except (AttributeError, ValueError, OSError):
        pass
    return 100


def _collect_event_latencies(
    timestamps_by_node: dict[str, list[float]],
    interval_ms: int,
) -> list[float]:
    """Compute non-negative scheduling jitter beyond `interval_ms` per node."""
    latencies: list[float] = []
    for times in timestamps_by_node.values():
        if len(times) < 2:
            continue
        for prev, curr in zip(times, times[1:]):
            delta_ms = (curr - prev) * 1000.0
            latencies.append(max(0.0, delta_ms - float(interval_ms)))
    return latencies


def run_size_benchmark(
    flow_bin: Path,
    graph_path: Path,
    size: int,
    duration_s: float,
    interval_ms: int,
    budgets: dict[str, float | int],
    *,
    extra_args: list[str] | None = None,
    proc_root: Path = Path("/proc"),
    sample_interval_s: float = 0.2,
    clk_tck: int | None = None,
    popen_factory: Callable[..., subprocess.Popen[str]] = subprocess.Popen,
) -> dict[str, Any]:
    """Run one generated graph under `flow_bin` and return structured metrics."""
    ticks = clk_tck or _clock_ticks_per_second()
    cmd = [str(flow_bin), "run", str(graph_path), *(extra_args or [])]
    self_fd_before = count_open_fds(proc_root / "self" / "fd")

    timestamps_by_node: dict[str, list[float]] = {}
    stderr_lines: list[str] = []
    events_observed = 0
    dropped_events = 0
    first_event_time: float | None = None
    event_lock = threading.Lock()

    t_start = time.monotonic()
    process = popen_factory(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )

    def read_stdout() -> None:
        nonlocal events_observed, dropped_events, first_event_time
        if process.stdout is None:
            return
        for raw in process.stdout:
            now = time.monotonic()
            line = raw.strip()
            if not line:
                continue
            node_id = "_stream"
            try:
                payload = json.loads(line)
                if isinstance(payload, dict):
                    node_id = str(payload.get("node") or payload.get("source") or "_stream")
                    if payload.get("dropped"):
                        with event_lock:
                            dropped_events += int(payload["dropped"])
            except json.JSONDecodeError:
                pass
            with event_lock:
                events_observed += 1
                if first_event_time is None:
                    first_event_time = now
                timestamps_by_node.setdefault(node_id, []).append(now)

    def read_stderr() -> None:
        if process.stderr is None:
            return
        for raw in process.stderr:
            stderr_lines.append(raw.rstrip("\n"))

    stdout_thread = threading.Thread(target=read_stdout, daemon=True)
    stderr_thread = threading.Thread(target=read_stderr, daemon=True)
    stdout_thread.start()
    stderr_thread.start()

    # Wait briefly for process startup / initial sample or early admission exit.
    startup_deadline = t_start + min(max(duration_s, 1.0), 5.0)
    first_sample: dict[str, int] | None = None
    while time.monotonic() < startup_deadline:
        if process.poll() is not None:
            break
        with event_lock:
            has_event = first_event_time is not None
        if has_event:
            first_sample = sample_process_metrics(process.pid, proc_root=proc_root)
            break
        time.sleep(0.05)

    if first_sample is None and process.poll() is None:
        first_sample = sample_process_metrics(process.pid, proc_root=proc_root)

    active_start = time.monotonic()
    active_end_target = active_start + duration_s
    peak_rss_bytes = first_sample["rss_bytes"] if first_sample else 0
    peak_threads = first_sample["threads"] if first_sample else 0
    peak_fd_count = first_sample["fd_count"] if first_sample else 0
    last_sample = first_sample
    child_pids_during: set[int] = set()

    while time.monotonic() < active_end_target and process.poll() is None:
        sample = sample_process_metrics(process.pid, proc_root=proc_root)
        if sample is not None:
            last_sample = sample
            peak_rss_bytes = max(peak_rss_bytes, sample["rss_bytes"])
            peak_threads = max(peak_threads, sample["threads"])
            peak_fd_count = max(peak_fd_count, sample["fd_count"])
        child_pids_during.update(list_child_pids(process.pid, proc_root=proc_root))
        time.sleep(sample_interval_s)

    active_elapsed_s = max(0.0, time.monotonic() - active_start)
    early_exit_code = process.poll()

    shutdown_start = time.monotonic()
    if early_exit_code is None:
        process.send_signal(signal.SIGTERM)
        try:
            process.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5.0)
    shutdown_ms = (time.monotonic() - shutdown_start) * 1000.0

    stdout_thread.join(timeout=2.0)
    stderr_thread.join(timeout=2.0)
    if process.stdout is not None:
        process.stdout.close()
    if process.stderr is not None:
        process.stderr.close()

    self_fd_after = count_open_fds(proc_root / "self" / "fd")
    fd_leaked = max(0, self_fd_after - self_fd_before)
    surviving_children = [
        pid for pid in child_pids_during if (proc_root / str(pid)).exists()
    ]

    stderr_text = "\n".join(stderr_lines).strip()
    admission_blocked = (
        early_exit_code not in (None, 0)
        and "exceeds max_nodes" in stderr_text
    )

    startup_ms = (
        (first_event_time - t_start) * 1000.0
        if first_event_time is not None
        else (active_start - t_start) * 1000.0
    )
    idle_cpu_percent = 0.0
    if first_sample is not None and last_sample is not None:
        idle_cpu_percent = compute_idle_cpu_percent(
            first_sample["cpu_jiffies"],
            last_sample["cpu_jiffies"],
            active_elapsed_s,
            clk_tck=ticks,
        )

    with event_lock:
        latencies = _collect_event_latencies(timestamps_by_node, interval_ms=interval_ms)

    result: dict[str, Any] = {
        "nodes": size,
        "graph_path": str(graph_path),
        "command": cmd,
        "admission_blocked": admission_blocked,
        "exit_code": early_exit_code if early_exit_code is not None else process.returncode,
        "error": (
            stderr_text or f"process exited early with code {early_exit_code}"
            if early_exit_code not in (None, 0) and not admission_blocked
            else None
        ),
        "diagnostic": stderr_text or None,
        "startup_ms": round(startup_ms, 3),
        "shutdown_ms": round(shutdown_ms, 3),
        "idle_window_s": round(active_elapsed_s, 3),
        "idle_cpu_percent": round(idle_cpu_percent, 3),
        "rss": {
            "total_bytes": last_sample["rss_bytes"] if last_sample else 0,
            "peak_bytes": peak_rss_bytes,
            "per_applet_bytes": round(peak_rss_bytes / float(size), 2) if size > 0 else 0.0,
        },
        "threads": {
            "peak": peak_threads,
            "per_applet": round(peak_threads / float(size), 3) if size > 0 else 0.0,
        },
        "fds": {
            "peak_active": peak_fd_count,
            "per_applet": round(peak_fd_count / float(size), 3) if size > 0 else 0.0,
            "harness_before": self_fd_before,
            "harness_after": self_fd_after,
            "leaked": fd_leaked,
        },
        "child_processes_leaked": len(surviving_children),
        "events_observed": events_observed,
        "dropped_events": dropped_events,
        "event_latency_ms": summarize_latencies(latencies),
    }
    result["budget_check"] = evaluate_budgets(result, budgets)
    return result


def build_report(
    *,
    sizes: tuple[int, ...],
    topology: str,
    interval_ms: int,
    duration_s: float,
    budgets: dict[str, float | int],
    results: list[dict[str, Any]],
) -> dict[str, Any]:
    overall_passed = bool(results) and all(
        entry.get("budget_check", {}).get("passed", False) for entry in results
    )
    return {
        "schema_version": SCHEMA_VERSION,
        "issue": 372,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "platform": {
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
            "python": platform.python_version(),
        },
        "config": {
            "sizes": list(sizes),
            "topology": topology,
            "interval_ms": interval_ms,
            "duration_s": duration_s,
            "default_admission_max_nodes": DEFAULT_MAX_NODES_LIMIT,
        },
        "budgets": dict(budgets),
        "results": results,
        "overall_passed": overall_passed,
    }


def _parse_sizes(raw: str) -> tuple[int, ...]:
    sizes = []
    for part in raw.split(","):
        text = part.strip()
        if not text:
            continue
        value = int(text)
        if value < 1:
            raise argparse.ArgumentTypeError(f"graph size must be positive, got {value}")
        sizes.append(value)
    if not sizes:
        raise argparse.ArgumentTypeError("at least one graph size is required")
    return tuple(sizes)


def _load_budgets(path: Path | None) -> dict[str, float | int]:
    budgets = dict(DEFAULT_BUDGETS)
    if path is not None:
        overrides = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(overrides, dict):
            raise ValueError("budgets file must contain a JSON object")
        for key, value in overrides.items():
            if not isinstance(value, (int, float)) or isinstance(value, bool) or value < 0:
                raise ValueError(f"invalid budget value for {key!r}: {value!r}")
            budgets[key] = value
    return budgets


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Scale benchmark harness for 100–1,000 persistent Execute applets (#372)."
    )
    parser.add_argument(
        "--sizes",
        type=_parse_sizes,
        default=DEFAULT_SIZES,
        help="Comma-separated node counts (default: 100,300,1000).",
    )
    parser.add_argument(
        "--topology",
        choices=VALID_TOPOLOGIES,
        default="timers",
        help="Graph topology to generate (default: timers).",
    )
    parser.add_argument(
        "--interval-ms",
        type=int,
        default=1000,
        help="Persistent timer interval in milliseconds (default: 1000).",
    )
    parser.add_argument(
        "--duration-s",
        type=float,
        default=10.0,
        help="Active measurement window per graph size in seconds (default: 10.0).",
    )
    parser.add_argument("--sink-applet", default="scale.sink")
    parser.add_argument("--sink-input", default="tick")
    parser.add_argument("--capacity", type=int, default=16)
    parser.add_argument("--policy", choices=VALID_POLICIES, default="drop newest")
    parser.add_argument(
        "--flow-bin",
        type=Path,
        help="Path to a prebuilt `flow` binary (required unless --generate-only or --check-report).",
    )
    parser.add_argument(
        "--extra-arg",
        action="append",
        default=[],
        help="Extra CLI argument forwarded to `flow run <graph>` (repeatable).",
    )
    parser.add_argument(
        "--generate-only",
        type=Path,
        help="Write generated `.program` graphs to this directory and exit without running.",
    )
    parser.add_argument(
        "--budgets",
        type=Path,
        help="Optional JSON file overriding default performance budgets.",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="Write structured JSON report to this path (defaults to stdout).",
    )
    parser.add_argument(
        "--check-report",
        type=Path,
        help="Re-evaluate an existing JSON report against budgets and exit non-zero on failure.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    budgets = _load_budgets(args.budgets)

    if args.check_report is not None:
        report = json.loads(args.check_report.read_text(encoding="utf-8"))
        results = report.get("results", [])
        for entry in results:
            entry["budget_check"] = evaluate_budgets(entry, budgets)
        report["budgets"] = dict(budgets)
        report["overall_passed"] = bool(results) and all(
            entry["budget_check"]["passed"] for entry in results
        )
        text = json.dumps(report, indent=2) + "\n"
        if args.output is not None:
            args.output.write_text(text, encoding="utf-8")
        else:
            sys.stdout.write(text)
        return 0 if report["overall_passed"] else 1

    if args.generate_only is not None:
        paths = write_graph_suite(
            args.generate_only,
            sizes=args.sizes,
            topology=args.topology,
            interval_ms=args.interval_ms,
            sink_applet=args.sink_applet,
            sink_input=args.sink_input,
            capacity=args.capacity,
            policy=args.policy,
        )
        summary = {
            "schema_version": SCHEMA_VERSION,
            "topology": args.topology,
            "generated": {str(size): str(path) for size, path in paths.items()},
        }
        text = json.dumps(summary, indent=2) + "\n"
        if args.output is not None:
            args.output.write_text(text, encoding="utf-8")
        else:
            sys.stdout.write(text)
        return 0

    if args.flow_bin is None:
        parser.error("--flow-bin is required unless --generate-only or --check-report is set")

    with tempfile.TemporaryDirectory(prefix="graph-scale-") as tmpdir:
        paths = write_graph_suite(
            Path(tmpdir),
            sizes=args.sizes,
            topology=args.topology,
            interval_ms=args.interval_ms,
            sink_applet=args.sink_applet,
            sink_input=args.sink_input,
            capacity=args.capacity,
            policy=args.policy,
        )
        results = [
            run_size_benchmark(
                args.flow_bin,
                paths[size],
                size,
                duration_s=args.duration_s,
                interval_ms=args.interval_ms,
                budgets=budgets,
                extra_args=args.extra_arg,
            )
            for size in args.sizes
        ]

    report = build_report(
        sizes=args.sizes,
        topology=args.topology,
        interval_ms=args.interval_ms,
        duration_s=args.duration_s,
        budgets=budgets,
        results=results,
    )
    text = json.dumps(report, indent=2) + "\n"
    if args.output is not None:
        args.output.write_text(text, encoding="utf-8")
    else:
        sys.stdout.write(text)
    return 0 if report["overall_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
