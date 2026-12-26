#!/usr/bin/env python3
"""Time the startup floor, a one-line program, a ten-step program, and a hot loop.

Each program runs through `execute run` against a staged installed-layout copy
of the given binary (identical bytes under `<tmp>/bin/execute` next to a copy
of the repo `manifests/` tree), so the default rows time exactly what an
installed binary runs: `default_manifest_dir` discovery plus the bundled-index
registry, with no manifest flags passed. `--version` measures the process floor
alone through the same staged copy. Passing `--manifest-dir` adds a second set
of rows that run the given binary with that explicit directory (the
manifest overlay / file-loaded registry path). The script prints median and 95th-percentile wall
time and, on Linux with GNU time, each child's peak resident set size.
With --ratio-baseline and --ratio-candidate, the tool instead compares two
stored tools/bash_compare.py reports and exits without timing anything: it
fails when any scenario's Execute/Bash ratio worsens by more than 10% over
the stored baseline.
Python 3.9+, standard library only.
"""
import argparse
from contextlib import contextmanager
import functools
import hashlib
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

RATIO_MAX_REGRESSION = 0.10  # same limit as check_bash_ratio_regression.MAX_REGRESSION

SMAPS_ROLLUP_FIELDS = (
    "Rss",
    "Pss",
    "Pss_Anon",
    "Pss_File",
    "Pss_Shmem",
    "Private_Clean",
    "Private_Dirty",
)
PAGE_FAULT_FIELDS = ("minflt", "majflt")
_SMAPS_LINE_RE = re.compile(r"^([A-Za-z_]+):\s*(\d+)\s*(?:kB|KiB)?\s*$")
_PROC_STAT_MARKER = "---EXECUTE-PROC-STAT---"

ONE_LINE = 'run printf with message "one"\n'
TEN_STEPS = "".join(f'run printf with message "step {n}"\n' for n in range(1, 11))
# One loop of 100000 in-process applet calls, the largest count the loop budget allows in one run.
HOT_LOOP = "repeat 100000 times\n  run number.to_text with value 7\n"

LABELS = (
    ("version", "process floor (--version)"),
    ("one_line", "one-line program"),
    ("ten_step", "ten-step program"),
    ("hot_loop", "hot loop (100000 applet calls)"),
)


def percentile(values, fraction):
    ordered = sorted(values)
    index = min(len(ordered) - 1, max(0, round(fraction * (len(ordered) - 1))))
    return ordered[index]


def parse_smaps_rollup(text):
    """Parse key KiB contributors from Linux /proc/<pid>/smaps_rollup text.

    Returns a dict containing every field in SMAPS_ROLLUP_FIELDS mapped to an
    int (KiB) or None when absent on an older kernel, or None when no known
    fields could be parsed.
    """
    if not text:
        return None
    parsed = {}
    target_fields = set(SMAPS_ROLLUP_FIELDS)
    for line in text.splitlines():
        match = _SMAPS_LINE_RE.match(line.strip())
        if match and match.group(1) in target_fields:
            parsed[match.group(1)] = int(match.group(2))
    if not parsed:
        return None
    return {field: parsed.get(field) for field in SMAPS_ROLLUP_FIELDS}


def parse_proc_stat_faults(text):
    """Parse minor and major page faults from Linux /proc/<pid>/stat text.

    Handles spaces and nested parentheses inside field 2 (comm) by slicing
    after the final ')'. Fields 10 and 12 (indices 7 and 9 after comm) are
    minflt and majflt. Returns {"minflt": int, "majflt": int} or None.
    """
    if not text:
        return None
    close_index = text.rfind(")")
    if close_index == -1:
        return None
    after_comm = text[close_index + 1:].split()
    if len(after_comm) <= 9:
        return None
    try:
        return {"minflt": int(after_comm[7]), "majflt": int(after_comm[9])}
    except ValueError:
        return None


def read_proc_rss_breakdown(pid=None, proc_root="/proc"):
    """Read smaps_rollup and stat page faults for pid under proc_root.

    Missing, unreadable, or unparseable procfs files degrade cleanly to None
    per section; returns None if neither source yielded data.
    """
    target = "self" if pid is None else str(pid)
    base = Path(proc_root) / target
    smaps = None
    faults = None
    try:
        smaps = parse_smaps_rollup((base / "smaps_rollup").read_text(encoding="utf-8", errors="replace"))
    except OSError:
        smaps = None
    try:
        faults = parse_proc_stat_faults((base / "stat").read_text(encoding="utf-8", errors="replace"))
    except OSError:
        faults = None
    if smaps is None and faults is None:
        return None
    return {"smaps_rollup_kb": smaps, "page_faults": faults}


def measure_process_rss_breakdown(command, proc_root="/proc"):
    """Run command on Linux and capture best-effort smaps_rollup and page faults.

    Reads /proc/<pid>/smaps_rollup and /proc/<pid>/stat while the child runs
    and falls back to per-child wait4 ru_minflt/ru_majflt if the child exits
    before /proc/<pid>/stat can be read. Returns None off Linux or when no
    measurement succeeds.
    """
    if sys.platform != "linux" and proc_root == "/proc":
        return None
    if not command:
        return None
    current_python = os.path.realpath(sys.executable)
    expected_exe = None
    try:
        candidate = Path(command[0])
        if candidate.is_file():
            expected_exe = os.path.realpath(str(candidate))
    except OSError:
        expected_exe = None
    try:
        proc = subprocess.Popen(
            command,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        return None

    last_smaps = None
    last_faults = None
    rusage = None
    first_poll = True
    try:
        while True:
            skip_pre_exec = False
            if expected_exe is not None and expected_exe != current_python:
                try:
                    live_exe = os.path.realpath(os.readlink(f"{proc_root}/{proc.pid}/exe"))
                    if live_exe == current_python:
                        skip_pre_exec = True
                except OSError:
                    pass
            if not skip_pre_exec:
                snapshot = read_proc_rss_breakdown(proc.pid, proc_root=proc_root)
                if snapshot is not None:
                    if snapshot.get("smaps_rollup_kb") is not None:
                        last_smaps = snapshot["smaps_rollup_kb"]
                    if snapshot.get("page_faults") is not None:
                        last_faults = snapshot["page_faults"]
            if hasattr(os, "wait4"):
                try:
                    waited_pid, status, rusage = os.wait4(proc.pid, os.WNOHANG)
                except ChildProcessError:
                    break
                if waited_pid != 0:
                    proc.returncode = os.waitstatus_to_exitcode(status)
                    break
            elif proc.poll() is not None:
                break
            if first_poll:
                first_poll = False
            else:
                time.sleep(0.0005)
    finally:
        if proc.returncode is None:
            proc.wait()

    smaps = last_smaps
    faults = last_faults
    if faults is None and rusage is not None:
        faults = {"minflt": int(rusage.ru_minflt), "majflt": int(rusage.ru_majflt)}
    if smaps is None and faults is None:
        return None
    return {"smaps_rollup_kb": smaps, "page_faults": faults}


def measure_bash_rss_breakdown(bash_binary=None, proc_root="/proc"):
    """Measure bash --norc --noprofile startup smaps_rollup and page faults.

    Uses shell builtins only so no extra child process is forked before reading
    /proc/$$/smaps_rollup and /proc/$$/stat. Returns None when unavailable.
    """
    if sys.platform != "linux" and proc_root == "/proc":
        return None
    resolved = bash_binary or shutil.which("bash")
    if not resolved:
        return None
    script = (
        'if [ -r "$1/$$/smaps_rollup" ]; then '
        'while IFS= read -r _l || [ -n "$_l" ]; do printf "%s\\n" "$_l"; done < "$1/$$/smaps_rollup"; '
        'fi; '
        f'printf -- "{_PROC_STAT_MARKER}\\n"; '
        'if [ -r "$1/$$/stat" ]; then '
        'IFS= read -r _s < "$1/$$/stat" && printf "%s\\n" "$_s"; '
        'fi'
    )
    try:
        completed = subprocess.run(
            [resolved, "--norc", "--noprofile", "-c", script, "_", str(proc_root)],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return None
    if completed.returncode != 0:
        return None
    if _PROC_STAT_MARKER in completed.stdout:
        smaps_text, stat_text = completed.stdout.split(_PROC_STAT_MARKER, 1)
    else:
        smaps_text, stat_text = completed.stdout, ""
    smaps = parse_smaps_rollup(smaps_text)
    faults = parse_proc_stat_faults(stat_text)
    if smaps is None and faults is None:
        return None
    return {"smaps_rollup_kb": smaps, "page_faults": faults}


def compare_rss_breakdowns(execute_breakdown, bash_breakdown):
    """Compare execute and bash startup RSS breakdown dicts.

    Computes delta (execute - bash) and ratio (execute / bash) for every field
    in SMAPS_ROLLUP_FIELDS and PAGE_FAULT_FIELDS, leaving unavailable metrics
    as None, and ranks the largest component contributors by delta descending.
    """
    exec_smaps = (execute_breakdown or {}).get("smaps_rollup_kb") or {}
    bash_smaps = (bash_breakdown or {}).get("smaps_rollup_kb") or {}
    smaps_comparison = {}
    component_deltas = {}
    for field in SMAPS_ROLLUP_FIELDS:
        exec_val = exec_smaps.get(field)
        bash_val = bash_smaps.get(field)
        delta = (exec_val - bash_val) if (exec_val is not None and bash_val is not None) else None
        ratio = (
            (exec_val / bash_val)
            if (exec_val is not None and bash_val is not None and bash_val > 0)
            else None
        )
        smaps_comparison[field] = {
            "execute_kb": exec_val,
            "bash_kb": bash_val,
            "delta_kb": delta,
            "ratio": ratio,
        }
        if delta is not None:
            component_deltas[field] = delta

    exec_faults = (execute_breakdown or {}).get("page_faults") or {}
    bash_faults = (bash_breakdown or {}).get("page_faults") or {}
    fault_comparison = {}
    for field in PAGE_FAULT_FIELDS:
        exec_val = exec_faults.get(field)
        bash_val = bash_faults.get(field)
        delta = (exec_val - bash_val) if (exec_val is not None and bash_val is not None) else None
        ratio = (
            (exec_val / bash_val)
            if (exec_val is not None and bash_val is not None and bash_val > 0)
            else None
        )
        fault_comparison[field] = {
            "execute": exec_val,
            "bash": bash_val,
            "delta": delta,
            "ratio": ratio,
        }

    preferred = [
        (field, component_deltas[field])
        for field in ("Pss_Anon", "Pss_File", "Pss_Shmem")
        if field in component_deltas
    ]
    if not preferred:
        preferred = [
            (field, component_deltas[field])
            for field in ("Private_Dirty", "Private_Clean")
            if field in component_deltas
        ]
    preferred.sort(key=lambda item: item[1], reverse=True)

    return {
        "smaps_rollup_kb": smaps_comparison,
        "page_faults": fault_comparison,
        "top_contributors": [
            {"field": field, "delta_kb": delta} for field, delta in preferred
        ],
    }


def collect_rss_breakdown_report(
    command,
    bash_binary=None,
    proc_root="/proc",
    process_measurer=None,
    bash_measurer=None,
):
    """Collect execute and bash startup RSS breakdowns and their comparison."""
    measure_exec = process_measurer or measure_process_rss_breakdown
    measure_bash = bash_measurer or measure_bash_rss_breakdown
    execute_breakdown = measure_exec(command, proc_root=proc_root)
    bash_breakdown = measure_bash(bash_binary=bash_binary, proc_root=proc_root)
    return {
        "execute": execute_breakdown,
        "bash": bash_breakdown,
        "comparison": compare_rss_breakdowns(execute_breakdown, bash_breakdown),
    }


def format_rss_breakdown(comparison, execute_label="execute", bash_label="bash"):
    """Format a compare_rss_breakdowns() result as concise human-readable text."""
    lines = [f"RSS breakdown ({execute_label} vs {bash_label}):"]
    smaps = comparison.get("smaps_rollup_kb", {})
    for field in SMAPS_ROLLUP_FIELDS:
        entry = smaps.get(field, {})
        exec_val = entry.get("execute_kb")
        bash_val = entry.get("bash_kb")
        delta = entry.get("delta_kb")
        ratio = entry.get("ratio")
        if exec_val is None and bash_val is None:
            lines.append(f"  {field}: unavailable")
            continue
        exec_text = "n/a" if exec_val is None else f"{exec_val} KiB"
        bash_text = "n/a" if bash_val is None else f"{bash_val} KiB"
        suffix = ""
        if delta is not None:
            suffix += f", delta {delta:+d} KiB"
        if ratio is not None:
            suffix += f" ({ratio:.2f}x)"
        lines.append(f"  {field}: {execute_label} {exec_text}, {bash_label} {bash_text}{suffix}")
    faults = comparison.get("page_faults", {})
    for field in PAGE_FAULT_FIELDS:
        entry = faults.get(field, {})
        exec_val = entry.get("execute")
        bash_val = entry.get("bash")
        delta = entry.get("delta")
        ratio = entry.get("ratio")
        if exec_val is None and bash_val is None:
            lines.append(f"  {field}: unavailable")
            continue
        exec_text = "n/a" if exec_val is None else f"{exec_val}"
        bash_text = "n/a" if bash_val is None else f"{bash_val}"
        suffix = ""
        if delta is not None:
            suffix += f", delta {delta:+d}"
        if ratio is not None:
            suffix += f" ({ratio:.2f}x)"
        lines.append(f"  {field}: {execute_label} {exec_text}, {bash_label} {bash_text}{suffix}")
    top = comparison.get("top_contributors") or []
    if top:
        summary = ", ".join(f"{item['field']} ({item['delta_kb']:+d} KiB)" for item in top)
        lines.append(f"  top contributors: {summary}")
    return "\n".join(lines)


@functools.lru_cache(maxsize=1)
def gnu_time():
    """Return GNU time when available; its child process reports per-run RSS."""
    if sys.platform != "linux":
        return None
    candidate = shutil.which("/usr/bin/time") or shutil.which("time")
    if not candidate:
        return None
    try:
        version = subprocess.run(
            [candidate, "--version"], capture_output=True, text=True, check=False
        )
    except OSError:
        return None
    version_text = f"{version.stdout}\n{version.stderr}".casefold()
    return candidate if version.returncode == 0 and "gnu time" in version_text else None


def run_once(command, rss_command=None):
    """Run one child and return (elapsed_ms, peak_rss_kb or None).

    Wall time uses direct subprocess execution, preserving the original timing
    method. A second, untimed GNU time invocation measures per-child RSS without
    inheriting Python's Linux high-water mark. Callers with side effects can pass
    a fresh `rss_command` so both invocations use independent state.
    """
    time_binary = gnu_time()
    with tempfile.TemporaryFile() as stderr:
        started = time.perf_counter()
        result = subprocess.run(command, stdout=subprocess.DEVNULL, stderr=stderr, check=False)
        elapsed = (time.perf_counter() - started) * 1000.0
        rss = None
        if time_binary and result.returncode == 0:
            rss_path = None
            try:
                with tempfile.NamedTemporaryFile(prefix="execute-rss-", delete=False) as output:
                    rss_path = output.name
                measured = subprocess.run(
                    [time_binary, "-f", "%M", "-o", rss_path, *(rss_command or command)],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    check=False,
                )
                if measured.returncode == 0:
                    rss = float(
                        Path(rss_path).read_text(encoding="utf-8").strip().splitlines()[-1]
                    )
            except (OSError, ValueError, IndexError):
                rss = None
            finally:
                if rss_path:
                    Path(rss_path).unlink(missing_ok=True)
        returncode = result.returncode
        stderr.seek(0)
        message = stderr.read().decode("utf-8", "replace").strip()
    return elapsed, rss, returncode, message


def repo_manifests():
    """Return the checkout's manifests tree next to this tool."""
    root = Path(__file__).resolve().parent.parent / "manifests"
    if not root.is_dir():
        raise RuntimeError(f"manifests tree {root} is missing; cannot stage the installed layout")
    return root


def stage_installed_binary(binary):
    """Stage an installed layout for default-manifest timing.

    Returns a context manager yielding a copy of `binary` placed as
    `<tmp>/bin/execute` next to a copy of the repo `manifests/` tree, which
    is the non-system layout `tools/package.py` installs. The copy is
    byte-identical to the given binary, so wall time and GNU-time RSS match
    the original; only `default_manifest_dir` discovery sees an installed
    tree, exactly as a packaged install would. Without this staging the
    default rows fail in a fresh build tree, because the release binary
    resolves its defaults from `<install_root>/manifests` (the source tree
    is a candidate in debug builds only) and an absent directory loads as
    an empty registry.
    """

    @contextmanager
    def staged():
        source = Path(binary)
        with tempfile.TemporaryDirectory(prefix="execute-installed-") as directory:
            root = Path(directory)
            (root / "bin").mkdir()
            dest = root / "bin" / source.name
            shutil.copyfile(source, dest)
            dest.chmod(0o755)
            shutil.copytree(repo_manifests(), root / "manifests")
            smoke = subprocess.run(
                [str(dest), "--version"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
            if smoke.returncode != 0:
                raise RuntimeError(
                    f"staged installed copy {dest} --version failed; refusing to time it"
                )
            yield dest

    return staged()


def time_program(binary, arguments, runs, warmup, label):
    command = [str(binary), *arguments]
    for _ in range(warmup):
        run_once(command)
    samples, rss_values = [], []
    for _ in range(runs):
        elapsed, rss, returncode, message = run_once(command)
        if returncode != 0:
            raise RuntimeError(f"{label} failed with status {returncode}: {message}")
        samples.append(elapsed)
        if rss is not None:
            rss_values.append(rss)
    return samples, (max(rss_values) if rss_values else None)


def budget_limit(budget, key, metric):
    """Use a row-specific limit, or reuse the base limit for manifest-dir rows."""
    limit = budget.get(f"{key}_{metric}")
    if limit is None and key.endswith("_manifest_dir"):
        limit = budget.get(f"{key.removesuffix('_manifest_dir')}_{metric}")
    return limit


def run_ratio_gate(baseline_path, candidate_path, max_regression=RATIO_MAX_REGRESSION):
    """Compare stored bash_compare reports. Return 0 when every Execute/Bash ratio
    stays within max_regression of the baseline, 1 on regression, 2 when a report
    is missing, unreadable, or not comparable."""
    # Imported here so loading this module by file path (as the tests do) needs no tools/ on sys.path.
    try:
        from check_bash_ratio_regression import evaluate as evaluate_ratios
    except ModuleNotFoundError:
        import importlib.util

        sibling = Path(__file__).resolve().parent / "check_bash_ratio_regression.py"
        spec = importlib.util.spec_from_file_location("check_bash_ratio_regression", sibling)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        evaluate_ratios = module.evaluate

    for path in (baseline_path, candidate_path):
        if not path.is_file():
            print(f"error: ratio report {path} does not exist", file=sys.stderr)
            return 2
    try:
        baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
        candidate = json.loads(candidate_path.read_text(encoding="utf-8"))
        comparisons, failures = evaluate_ratios(baseline, candidate, max_regression)
    except (OSError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    for key, before, after, regression in comparisons:
        print(f"{key}: Execute/Bash ratio {before:.3f}x -> {after:.3f}x ({regression:+.1%})")
    if failures:
        print(
            f"error: Execute/Bash ratio regressed by more than {max_regression:.0%} in: "
            + ", ".join(failures),
            file=sys.stderr,
        )
        return 1
    print(f"all Execute/Bash ratios remain within {max_regression:.0%} of the stored baseline")
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", type=Path)
    parser.add_argument("budget", type=Path)
    parser.add_argument("--ratio-baseline", type=Path, help="stored bash_compare report for the ratio gate")
    parser.add_argument("--ratio-candidate", type=Path, help="current bash_compare report for the ratio gate")
    parser.add_argument(
        "--ratio-max-regression-percent",
        type=float,
        default=RATIO_MAX_REGRESSION * 100,
        help="maximum allowed Execute/Bash ratio regression (default: 10)",
    )
    parser.add_argument("--manifest-dir", type=Path, help="also select an explicit manifest directory")
    parser.add_argument(
        "--require-rss",
        action="store_true",
        help="fail unless Linux GNU time reports per-child RSS for every workload",
    )
    parser.add_argument(
        "--rss-breakdown",
        action="store_true",
        help="report opt-in Linux /proc smaps_rollup and page-fault breakdown vs bash",
    )
    parser.add_argument("--runs", type=int, default=20)
    parser.add_argument("--warmup", type=int, default=2)
    parser.add_argument("--json-out", type=Path, help="retain per-workload samples for budget regeneration")
    parser.add_argument("--run-id", default=None, help="retained sample run id (defaults to GITHUB_RUN_ID or 'local')")
    args = parser.parse_args(argv)

    if args.ratio_baseline or args.ratio_candidate:
        if not (args.ratio_baseline and args.ratio_candidate):
            print("error: --ratio-baseline and --ratio-candidate must be given together", file=sys.stderr)
            return 2
        return run_ratio_gate(
            args.ratio_baseline, args.ratio_candidate, args.ratio_max_regression_percent / 100
        )

    if not args.binary.is_file():
        print(f"error: {args.binary} is not a built executable", file=sys.stderr)
        return 1
    if args.runs < 1:
        print("error: --runs must be at least 1", file=sys.stderr)
        return 1
    if args.warmup < 0:
        print("error: --warmup must be non-negative", file=sys.stderr)
        return 1
    budget = json.loads(args.budget.read_text(encoding="utf-8"))

    results = {}
    rss_breakdown_report = None
    with tempfile.TemporaryDirectory(prefix="execute-latency-") as directory, stage_installed_binary(
        args.binary
    ) as installed:
        programs = {
            "one_line": (Path(directory) / "one_line.program", ONE_LINE),
            "ten_step": (Path(directory) / "ten_step.program", TEN_STEPS),
            "hot_loop": (Path(directory) / "hot_loop.program", HOT_LOOP),
        }
        for path, source in programs.values():
            path.write_text(source, encoding="utf-8")
        default_plans = {"version": (installed, ["--version"])}
        for key, (path, _) in programs.items():
            default_plans[key] = (installed, ["run", str(path)])
            if args.manifest_dir:
                default_plans[f"{key}_manifest_dir"] = (
                    args.binary,
                    ["run", str(path), "--manifest-dir", str(args.manifest_dir)],
                )
        for key, (runner, arguments) in default_plans.items():
            runs = max(3, args.runs // 4) if key.startswith("hot_loop") else args.runs
            samples, peak = time_program(runner, arguments, runs, args.warmup, key)
            results[key] = {
                "median_ms": statistics.median(samples),
                "p95_ms": percentile(samples, 0.95),
                "runs": len(samples),
                "max_rss_kb": peak,
            }
        if args.rss_breakdown:
            rss_breakdown_report = collect_rss_breakdown_report([str(installed), "--version"])

    if args.json_out is not None:
        source_revision = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=Path.cwd(), capture_output=True,
            text=True, check=False,
        )
        try:
            binary_digest = hashlib.sha256(args.binary.read_bytes()).hexdigest()
        except OSError:
            binary_digest = None
        payload = {
            "metadata": {
                "source_revision": source_revision.stdout.strip() if source_revision.returncode == 0 else None,
                "run_id": args.run_id or os.environ.get("GITHUB_RUN_ID", "local"),
                "platform": platform.platform(),
                "machine": platform.machine(),
                "python": platform.python_version(),
                "binary_sha256": binary_digest,
                "manifest_dir": str(args.manifest_dir) if args.manifest_dir else None,
                "staged_installed_layout": True,
            },
            "results": {
                key: {
                    "median_ms": measured["median_ms"],
                    "p95_ms": measured["p95_ms"],
                    "runs": measured["runs"],
                    "max_rss_kb": measured["max_rss_kb"],
                }
                for key, measured in results.items()
            },
        }
        if rss_breakdown_report is not None:
            payload["rss_breakdown"] = rss_breakdown_report
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            json.dumps(payload, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )

    failures = []
    if args.require_rss:
        missing = [key for key, measured in results.items() if measured["max_rss_kb"] is None]
        if missing:
            failures.append(
                "per-child RSS was not measured for: " + ", ".join(missing)
                + " (GNU time is required on Linux)"
            )
        else:
            version_rss = results["version"]["max_rss_kb"]
            hot_loop_rss = results["hot_loop"]["max_rss_kb"]
            relationship = "differs from" if version_rss != hot_loop_rss else "matches"
            print(f"process-floor RSS {relationship} hot-loop RSS: {version_rss:.0f} vs {hot_loop_rss:.0f} KiB")
            if version_rss == hot_loop_rss:
                # Identical peaks mean the rows still share one high-water mark (the old wait4 parent peak).
                failures.append(
                    f"process-floor RSS equals hot-loop RSS ({version_rss:.0f} KiB); per-child RSS is not separated"
                )
    labels = dict(LABELS)
    for key in results:
        if key.endswith("_manifest_dir"):
            base_key = key.removesuffix("_manifest_dir")
            base_label = dict(LABELS)[base_key]
            labels[key] = f"{base_label} (--manifest-dir)"
    for key, label in labels.items():
        measured = results[key]
        print(
            f"{label}: median {measured['median_ms']:.1f} ms, "
            f"p95 {measured['p95_ms']:.1f} ms over {measured['runs']} runs"
        )
        if measured["max_rss_kb"] is None:
            print("  peak RSS: not measured on this platform")
        else:
            print(f"  peak RSS {measured['max_rss_kb']:.0f} KiB")
        if key == "one_line_manifest_dir" and "one_line" in results:
            default_median = results["one_line"]["median_ms"]
            if default_median > 0:
                delta = measured["median_ms"] - default_median
                pct = (delta / default_median) * 100.0
                print(f"  vs default: {delta:+.1f} ms ({pct:+.1f}%)")
        limit = budget_limit(budget, key, "median_ms")
        if limit is None:
            print(f"  no {key}_median_ms budget recorded; reported, not enforced")
        elif measured["median_ms"] > limit:
            failures.append(
                f"{label} median {measured['median_ms']:.1f} ms exceeds the {limit} ms budget"
            )
        else:
            print(f"  within budget: {measured['median_ms']:.1f} <= {limit} ms")
        rss_limit = budget_limit(budget, key, "max_rss_kb")
        if measured["max_rss_kb"] is not None:
            if rss_limit is None:
                print(f"  no {key}_max_rss_kb budget recorded; reported, not enforced")
            elif measured["max_rss_kb"] > rss_limit:
                failures.append(
                    f"{label} peak RSS {measured['max_rss_kb']:.0f} KiB exceeds the {rss_limit} KiB budget"
                )
            else:
                print(f"  RSS within budget: {measured['max_rss_kb']:.0f} <= {rss_limit} KiB")
    if rss_breakdown_report is not None:
        print(format_rss_breakdown(rss_breakdown_report["comparison"]))
    for failure in failures:
        print(f"error: {failure}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
