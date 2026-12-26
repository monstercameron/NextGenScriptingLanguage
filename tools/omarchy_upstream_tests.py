#!/usr/bin/env python3
"""Run Omarchy's upstream shell tests against ported commands via safe shims.

For a target Omarchy checkout, this harness copies the upstream tree into two fresh
temporary checkouts (`baseline/` and `shimmed/`) without modifying the upstream
directory in place. It overlays ported Execute `.program` commands discovered from
`examples/omarchy-rewrites/` and `examples/omarchy-rewrites/helpers/` onto
`shimmed/bin/` as safe executable Bash shim scripts:

  exec "$EXECUTE_BIN" run "$PORT_PROGRAM" -- "$@"

Commands that upstream tests `source` (instead of running through `bash "$ROOT/bin/..."`)
are reported as incompatible by design and are not replaced with an `exec` shim,
because `exec` would terminate the sourcing test shell.

The harness runs the discovered shell tests in both baseline and shimmed modes,
computes per-port certification status (`certified`, `partial`, `failing`,
`no_upstream_test`), and emits deterministic JSON and/or Markdown reports.

Standard library only.
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import omarchy_upstream_map as upstream_map  # noqa: E402

REPO_ROOT = upstream_map.REPO_ROOT
DEFAULT_REWRITES_DIR = upstream_map.DEFAULT_REWRITES_DIR
DEFAULT_HELPERS_DIR = upstream_map.DEFAULT_HELPERS_DIR
DEFAULT_TEST_DIRS = ("test/shell.d", "test/acceptance.d")
DEFAULT_TIMEOUT = 60

VALID_COMMAND_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
SHELL_SHEBANG_RE = re.compile(r"^#!\s*(?:/usr/bin/env\s+)?(?:(?:/usr)?/bin/)?(?:bash|sh)\b")


def _shell_quote(value: str) -> str:
    """Single-quote a string safely for POSIX/Bash scripts."""
    return "'" + value.replace("'", "'\\''") + "'"


def _validate_command_name(name: str) -> str:
    if not VALID_COMMAND_RE.match(name) or ".." in name:
        raise ValueError(f"unsafe command name for shim: {name!r}")
    return name


def render_shim(
    execute_bin: Path,
    port_program: Path,
    *,
    manifest_dir: Path | None = None,
) -> str:
    """Render a safe executable Bash shim that execs `execute run <program>`."""
    lines = [
        "#!/usr/bin/env bash",
        "set -euo pipefail",
        f"EXECUTE_BIN={_shell_quote(str(execute_bin.resolve()))}",
        f"PORT_PROGRAM={_shell_quote(str(port_program.resolve()))}",
    ]
    if manifest_dir is not None:
        lines.append(f"MANIFEST_DIR={_shell_quote(str(manifest_dir.resolve()))}")
        lines.append('exec "$EXECUTE_BIN" run "$PORT_PROGRAM" --manifest-dir "$MANIFEST_DIR" -- "$@"')
    else:
        lines.append('exec "$EXECUTE_BIN" run "$PORT_PROGRAM" -- "$@"')
    return "\n".join(lines) + "\n"


def _copy_checkout(src: Path, dst: Path) -> None:
    """Copy `src` to `dst` preserving symlinks and modes, skipping `.git`."""
    shutil.copytree(
        src,
        dst,
        symlinks=True,
        ignore=shutil.ignore_patterns(".git"),
    )


def _is_shell_test_file(path: Path) -> bool:
    if not path.is_file():
        return False
    if path.suffix == ".sh":
        return True
    try:
        mode = path.stat().st_mode
        if mode & (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH):
            return True
        first_line = path.read_bytes()[:256].decode("utf-8", errors="replace").splitlines()
    except OSError:
        return False
    if first_line and SHELL_SHEBANG_RE.match(first_line[0]):
        return True
    return False


def discover_test_files(
    checkout_root: Path,
    test_dirs: list[str] | tuple[str, ...] = DEFAULT_TEST_DIRS,
    *,
    exclude_globs: list[str] | tuple[str, ...] = (),
) -> list[str]:
    """Return sorted POSIX paths (relative to `checkout_root`) of runnable shell tests."""
    found: list[str] = []
    seen: set[str] = set()
    for rel_dir in test_dirs:
        base = checkout_root / rel_dir
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*")):
            if not _is_shell_test_file(path):
                continue
            rel = path.relative_to(checkout_root).as_posix()
            if rel in seen:
                continue
            if any(fnmatch.fnmatch(rel, pattern) for pattern in exclude_globs):
                continue
            seen.add(rel)
            found.append(rel)
    return sorted(found)


def scan_checkout_tests(
    checkout_root: Path,
    test_files: list[str],
) -> dict[str, Any]:
    """Scan selected test files for `bash "$ROOT/bin/NAME"` calls and `source` lines."""
    commands: dict[str, dict[str, int]] = {}
    sourced: dict[str, set[str]] = {}
    per_file_calls: dict[str, dict[str, int]] = {}
    per_file_sourced: dict[str, list[str]] = {}

    for rel in sorted(test_files):
        path = checkout_root / rel
        try:
            if path.stat().st_size > upstream_map.MAX_BYTES:
                continue
            text = path.read_bytes().decode("utf-8", errors="replace")
        except OSError:
            continue
        calls, names = upstream_map.scan_text(text)
        if calls:
            per_file_calls[rel] = dict(sorted(calls.items()))
            for cmd, count in calls.items():
                commands.setdefault(cmd, {})[rel] = count
        if names:
            sorted_names = sorted(names)
            per_file_sourced[rel] = sorted_names
            for cmd in sorted_names:
                sourced.setdefault(cmd, set()).add(rel)

    return {
        "files_scanned": len(test_files),
        "commands": {
            name: {
                "total_calls": sum(files.values()),
                "files": dict(sorted(files.items())),
            }
            for name, files in sorted(commands.items())
        },
        "sourced": {name: sorted(files) for name, files in sorted(sourced.items())},
        "per_file_calls": dict(sorted(per_file_calls.items())),
        "per_file_sourced": dict(sorted(per_file_sourced.items())),
    }


def overlay_shims(
    shimmed_root: Path,
    ports: dict[str, dict[str, Any]],
    execute_bin: Path,
    *,
    sourced_commands: set[str] | None = None,
    manifest_dir: Path | None = None,
    overlay_missing: bool = False,
    only_commands: set[str] | None = None,
) -> dict[str, Any]:
    """Overlay executable shims onto `shimmed_root/bin/` without touching upstream."""
    bin_dir = shimmed_root / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    sourced = sourced_commands or set()

    overlaid: dict[str, dict[str, Any]] = {}
    skipped_sourced: list[str] = []
    skipped_missing: list[str] = []

    for command in sorted(ports):
        if only_commands and command not in only_commands:
            continue
        _validate_command_name(command)
        port = ports[command]
        target = bin_dir / command
        replaced_existing = target.exists() or target.is_symlink()

        if command in sourced:
            skipped_sourced.append(command)
            continue
        if not replaced_existing and not overlay_missing:
            skipped_missing.append(command)
            continue

        shim_content = render_shim(
            execute_bin,
            Path(port["program_path"]),
            manifest_dir=manifest_dir,
        )
        if target.is_symlink() or target.exists():
            target.unlink()
        target.write_text(shim_content, encoding="utf-8")
        os.chmod(
            target,
            stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH,
        )
        overlaid[command] = {
            "command": command,
            "kind": port["kind"],
            "program": port["program"],
            "replaced_existing": replaced_existing,
        }

    return {
        "overlaid": overlaid,
        "skipped_sourced": sorted(skipped_sourced),
        "skipped_missing_in_upstream": sorted(skipped_missing),
    }


def _run_one_test(
    checkout_root: Path,
    rel_test: str,
    *,
    timeout: int = DEFAULT_TIMEOUT,
) -> dict[str, Any]:
    """Execute one upstream shell test inside `checkout_root` using bash."""
    test_path = checkout_root / rel_test
    env = os.environ.copy()
    env["ROOT"] = str(checkout_root)
    env["OMARCHY_PATH"] = str(checkout_root)

    try:
        completed = subprocess.run(
            ["bash", str(test_path)],
            cwd=str(checkout_root),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
        )
        return {
            "exit_code": completed.returncode,
            "passed": completed.returncode == 0,
            "timed_out": False,
        }
    except subprocess.TimeoutExpired:
        return {
            "exit_code": None,
            "passed": False,
            "timed_out": True,
        }
    except OSError as exc:
        return {
            "exit_code": None,
            "passed": False,
            "timed_out": False,
            "error": str(exc),
        }


def _classify_test_outcome(
    baseline: dict[str, Any],
    shimmed: dict[str, Any],
    *,
    incompatible_sourced: bool,
) -> str:
    if incompatible_sourced:
        return "incompatible_sourced"
    b_ok = bool(baseline["passed"])
    s_ok = bool(shimmed["passed"])
    if b_ok and s_ok:
        return "pass"
    if b_ok and not s_ok:
        return "regression"
    if not b_ok and s_ok:
        return "improved"
    return "baseline_fail"


def _compute_port_status(
    *,
    tests_total: int,
    tests_passed: int,
    tests_improved: int,
    tests_regressed: int,
    tests_baseline_failed: int,
    tests_incompatible_sourced: int,
) -> str:
    """Compute certification status for one ported command."""
    if tests_total == 0:
        return "no_upstream_test"
    shimmed_ok = tests_passed + tests_improved
    if (
        tests_regressed == 0
        and tests_baseline_failed == 0
        and tests_incompatible_sourced == 0
    ):
        return "certified"
    if shimmed_ok > 0:
        return "partial"
    return "failing"


def _summarize_certification(
    ports: dict[str, dict[str, Any]],
    scan: dict[str, Any],
    test_results: dict[str, dict[str, Any]],
    overlaid: dict[str, dict[str, Any]],
    *,
    only_commands: set[str] | None = None,
) -> tuple[dict[str, dict[str, Any]], dict[str, int]]:
    commands = scan["commands"]
    sourced = scan["sourced"]

    port_reports: dict[str, dict[str, Any]] = {}
    status_counts = {
        "certified": 0,
        "partial": 0,
        "failing": 0,
        "no_upstream_test": 0,
    }

    for command in sorted(ports):
        if only_commands and command not in only_commands:
            continue
        port = ports[command]
        call_info = commands.get(command)
        called_files = sorted(call_info["files"]) if call_info else []
        sourced_files = sorted(sourced.get(command, []))
        all_files = sorted(set(called_files) | set(sourced_files))

        passed = 0
        improved = 0
        regressed = 0
        baseline_failed = 0
        incompatible = 0
        file_statuses: dict[str, str] = {}

        for rel in all_files:
            if rel in sourced_files:
                file_statuses[rel] = "incompatible_sourced"
                incompatible += 1
                continue
            outcome = test_results[rel]["outcome"]
            file_statuses[rel] = outcome
            if outcome == "pass":
                passed += 1
            elif outcome == "improved":
                improved += 1
            elif outcome == "regression":
                regressed += 1
            elif outcome == "baseline_fail":
                baseline_failed += 1
            elif outcome == "incompatible_sourced":
                incompatible += 1

        status = _compute_port_status(
            tests_total=len(all_files),
            tests_passed=passed,
            tests_improved=improved,
            tests_regressed=regressed,
            tests_baseline_failed=baseline_failed,
            tests_incompatible_sourced=incompatible,
        )
        status_counts[status] += 1

        port_reports[command] = {
            "command": command,
            "kind": port["kind"],
            "name": port["name"],
            "program": port["program"],
            "aliases": list(port["aliases"]),
            "overlaid": command in overlaid,
            "status": status,
            "tests_total": len(all_files),
            "tests_passed": passed,
            "tests_improved": improved,
            "tests_regressed": regressed,
            "tests_baseline_failed": baseline_failed,
            "tests_incompatible_sourced": incompatible,
            "upstream_files": file_statuses,
            "sourced_in": sourced_files,
        }

    return port_reports, status_counts


def run_upstream_tests(
    upstream_root: Path,
    execute_bin: Path,
    *,
    rewrites_dir: Path = DEFAULT_REWRITES_DIR,
    helpers_dir: Path = DEFAULT_HELPERS_DIR,
    prefer: str = "rewrites",
    test_dirs: list[str] | tuple[str, ...] = DEFAULT_TEST_DIRS,
    exclude_globs: list[str] | tuple[str, ...] = (),
    manifest_dir: Path | None = None,
    timeout: int = DEFAULT_TIMEOUT,
    overlay_missing: bool = False,
    only_commands: set[str] | None = None,
) -> dict[str, Any]:
    """Run upstream shell tests in baseline vs shimmed temporary checkouts."""
    upstream_root = upstream_root.resolve()
    execute_bin = execute_bin.resolve()

    if not upstream_root.is_dir():
        raise FileNotFoundError(f"upstream root is not a directory: {upstream_root}")
    if not (upstream_root / "bin").is_dir():
        raise FileNotFoundError(f"upstream root has no bin/ directory: {upstream_root}")
    if not execute_bin.is_file():
        raise FileNotFoundError(f"execute binary not found: {execute_bin}")
    if not os.access(execute_bin, os.X_OK):
        raise PermissionError(f"execute binary is not executable: {execute_bin}")

    ports = upstream_map.discover_ports(
        rewrites_dir=rewrites_dir,
        helpers_dir=helpers_dir,
        prefer=prefer,
    )

    test_files = discover_test_files(
        upstream_root,
        test_dirs=test_dirs,
        exclude_globs=exclude_globs,
    )
    scan = scan_checkout_tests(upstream_root, test_files)

    active_ports = {
        cmd: info for cmd, info in ports.items() if not only_commands or cmd in only_commands
    }
    sourced_ported_commands = {
        cmd for cmd in active_ports if cmd in scan["sourced"]
    }
    # Any test that sources a ported command is incompatible by design and skipped in shimmed mode.
    incompatible_test_files = {
        rel
        for cmd in sourced_ported_commands
        for rel in scan["sourced"].get(cmd, [])
    }

    with tempfile.TemporaryDirectory(prefix="omarchy-upstream-tests-") as tmp:
        tmp_path = Path(tmp)
        baseline_root = tmp_path / "baseline"
        shimmed_root = tmp_path / "shimmed"

        _copy_checkout(upstream_root, baseline_root)
        _copy_checkout(upstream_root, shimmed_root)

        overlay_info = overlay_shims(
            shimmed_root,
            ports,
            execute_bin,
            sourced_commands=sourced_ported_commands,
            manifest_dir=manifest_dir,
            overlay_missing=overlay_missing,
            only_commands=only_commands,
        )

        test_results: dict[str, dict[str, Any]] = {}
        baseline_passed = 0
        baseline_failed = 0
        shimmed_passed = 0
        shimmed_failed = 0
        regressions: list[str] = []
        improved: list[str] = []
        baseline_failures: list[str] = []
        incompatible_tests: list[str] = []

        for rel in test_files:
            incompatible_sourced = rel in incompatible_test_files
            base_res = _run_one_test(baseline_root, rel, timeout=timeout)
            if base_res["passed"]:
                baseline_passed += 1
            else:
                baseline_failed += 1

            if incompatible_sourced:
                shim_res = {
                    "exit_code": None,
                    "passed": False,
                    "timed_out": False,
                    "skipped": True,
                }
                outcome = "incompatible_sourced"
                incompatible_tests.append(rel)
            else:
                shim_res = _run_one_test(shimmed_root, rel, timeout=timeout)
                if shim_res["passed"]:
                    shimmed_passed += 1
                else:
                    shimmed_failed += 1
                outcome = _classify_test_outcome(
                    base_res,
                    shim_res,
                    incompatible_sourced=False,
                )
                if outcome == "regression":
                    regressions.append(rel)
                elif outcome == "improved":
                    improved.append(rel)
                elif outcome == "baseline_fail":
                    baseline_failures.append(rel)

            test_results[rel] = {
                "file": rel,
                "baseline": base_res,
                "shimmed": shim_res,
                "outcome": outcome,
                "calls": list(scan["per_file_calls"].get(rel, {}).keys()),
                "sourced": list(scan["per_file_sourced"].get(rel, [])),
            }

    port_reports, status_counts = _summarize_certification(
        ports,
        scan,
        test_results,
        overlay_info["overlaid"],
        only_commands=only_commands,
    )

    aliases_summary: dict[str, dict[str, Any]] = {}
    for cmd, info in sorted(active_ports.items()):
        for alias in info["aliases"]:
            call_info = scan["commands"].get(alias)
            aliases_summary[alias] = {
                "alias_of": cmd,
                "program": info["program"],
                "total_calls": int(call_info["total_calls"]) if call_info else 0,
                "files": sorted(call_info["files"]) if call_info else [],
                "sourced_in": sorted(scan["sourced"].get(alias, [])),
            }

    return {
        "schema": "omarchy-upstream-tests/1",
        "prefer": prefer,
        "test_dirs": list(test_dirs),
        "exclude_globs": list(exclude_globs),
        "summary": {
            "tests_total": len(test_files),
            "baseline_passed": baseline_passed,
            "baseline_failed": baseline_failed,
            "shimmed_passed": shimmed_passed,
            "shimmed_failed": shimmed_failed,
            "regressions": len(regressions),
            "improved": len(improved),
            "baseline_failures": len(baseline_failures),
            "incompatible_sourced": len(incompatible_tests),
            "overlaid_commands": len(overlay_info["overlaid"]),
            "ports_total": len(port_reports),
            "ports_by_status": status_counts,
        },
        "overlay": {
            "overlaid": dict(sorted(overlay_info["overlaid"].items())),
            "skipped_sourced": overlay_info["skipped_sourced"],
            "skipped_missing_in_upstream": overlay_info["skipped_missing_in_upstream"],
        },
        "regressions": sorted(regressions),
        "improved": sorted(improved),
        "baseline_failures": sorted(baseline_failures),
        "incompatible_sourced_tests": sorted(incompatible_tests),
        "ports": port_reports,
        "aliases": dict(sorted(aliases_summary.items())),
        "tests": dict(sorted(test_results.items())),
    }


def render_json(report: dict[str, Any]) -> str:
    """Render a deterministic JSON report."""
    return json.dumps(report, indent=2, sort_keys=True) + "\n"


def render_markdown(report: dict[str, Any]) -> str:
    """Render a deterministic Markdown summary report."""
    summary = report["summary"]
    counts = summary["ports_by_status"]
    lines = [
        "# Omarchy Upstream Test Certification Report",
        "",
        "## Summary",
        "",
        "| Metric | Count |",
        "| --- | ---: |",
        f"| Tests total | {summary['tests_total']} |",
        f"| Baseline passed | {summary['baseline_passed']} |",
        f"| Baseline failed | {summary['baseline_failed']} |",
        f"| Shimmed passed | {summary['shimmed_passed']} |",
        f"| Shimmed failed | {summary['shimmed_failed']} |",
        f"| Regressions (baseline pass, shimmed fail) | {summary['regressions']} |",
        f"| Improved (baseline fail, shimmed pass) | {summary['improved']} |",
        f"| Baseline failures (fail in both) | {summary['baseline_failures']} |",
        f"| Incompatible sourced tests | {summary['incompatible_sourced']} |",
        f"| Overlaid commands | {summary['overlaid_commands']} |",
        f"| Ports certified | {counts['certified']} |",
        f"| Ports partial | {counts['partial']} |",
        f"| Ports failing | {counts['failing']} |",
        f"| Ports without upstream test | {counts['no_upstream_test']} |",
        "",
        "## Port Certification",
        "",
        "| Command | Kind | Status | Tests | Passed | Improved | Regressed | Baseline Fail | Sourced | Program |",
        "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for command, info in report["ports"].items():
        lines.append(
            f"| `{command}` | {info['kind']} | `{info['status']}` | "
            f"{info['tests_total']} | {info['tests_passed']} | {info['tests_improved']} | "
            f"{info['tests_regressed']} | {info['tests_baseline_failed']} | "
            f"{info['tests_incompatible_sourced']} | `{info['program']}` |"
        )

    if report["tests"]:
        lines.extend(
            [
                "",
                "## Test Results",
                "",
                "| Test | Baseline | Shimmed | Outcome |",
                "| --- | --- | --- | --- |",
            ]
        )
        for rel, entry in report["tests"].items():
            b_label = "pass" if entry["baseline"]["passed"] else "fail"
            if entry["shimmed"].get("skipped"):
                s_label = "skipped"
            else:
                s_label = "pass" if entry["shimmed"]["passed"] else "fail"
            lines.append(f"| `{rel}` | {b_label} | {s_label} | `{entry['outcome']}` |")

    if report["incompatible_sourced_tests"]:
        lines.extend(["", "## Incompatible Sourced Tests", ""])
        for rel in report["incompatible_sourced_tests"]:
            lines.append(f"- `{rel}`")

    if report["aliases"]:
        lines.extend(
            [
                "",
                "## Helper Aliases",
                "",
                "| Alias | Primary Command | Calls | Program |",
                "| --- | --- | ---: | --- |",
            ]
        )
        for alias, info in report["aliases"].items():
            lines.append(
                f"| `{alias}` | `{info['alias_of']}` | {info['total_calls']} | `{info['program']}` |"
            )

    return "\n".join(lines) + "\n"


def _default_execute_bin() -> Path:
    candidate = REPO_ROOT / "target" / "release" / "execute"
    if candidate.is_file():
        return candidate
    found = shutil.which("execute")
    if found:
        return Path(found)
    return candidate


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("upstream_root", type=Path, help="path to an Omarchy checkout (read-only)")
    parser.add_argument(
        "--execute-bin",
        type=Path,
        default=None,
        help="path to the execute binary invoked by shims",
    )
    parser.add_argument(
        "--rewrites-dir",
        type=Path,
        default=DEFAULT_REWRITES_DIR,
        help="directory containing Omarchy rewrite .program files",
    )
    parser.add_argument(
        "--helpers-dir",
        type=Path,
        default=DEFAULT_HELPERS_DIR,
        help="directory containing typed Omarchy helper modules",
    )
    parser.add_argument(
        "--prefer",
        choices=("rewrites", "helpers"),
        default="rewrites",
        help="active implementation when both a rewrite and helper cover a command",
    )
    parser.add_argument(
        "--test-dir",
        dest="test_dirs",
        action="append",
        default=None,
        help="upstream test directory relative to upstream_root (repeatable)",
    )
    parser.add_argument(
        "--exclude",
        dest="exclude_globs",
        action="append",
        default=[],
        help="glob pattern of test paths to exclude (repeatable)",
    )
    parser.add_argument(
        "--manifest-dir",
        type=Path,
        default=None,
        help="optional manifest directory forwarded to execute run",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=DEFAULT_TIMEOUT,
        help="per-test timeout in seconds (default: 60)",
    )
    parser.add_argument(
        "--only",
        dest="only_commands",
        action="append",
        default=None,
        help="limit overlay and certification report to the named command (repeatable)",
    )
    parser.add_argument(
        "--overlay-missing",
        action="store_true",
        help="write shims even for ported commands absent from upstream bin/",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="write deterministic JSON report to this path",
    )
    parser.add_argument(
        "--markdown-out",
        type=Path,
        default=None,
        help="write deterministic Markdown report to this path",
    )
    parser.add_argument(
        "--format",
        choices=("markdown", "json"),
        default="markdown",
        help="stdout report format (default: markdown)",
    )
    args = parser.parse_args(argv)

    execute_bin = args.execute_bin if args.execute_bin is not None else _default_execute_bin()
    test_dirs = tuple(args.test_dirs) if args.test_dirs else DEFAULT_TEST_DIRS
    only_commands = set(args.only_commands) if args.only_commands else None

    try:
        report = run_upstream_tests(
            args.upstream_root,
            execute_bin,
            rewrites_dir=args.rewrites_dir,
            helpers_dir=args.helpers_dir,
            prefer=args.prefer,
            test_dirs=test_dirs,
            exclude_globs=args.exclude_globs,
            manifest_dir=args.manifest_dir,
            timeout=args.timeout,
            overlay_missing=args.overlay_missing,
            only_commands=only_commands,
        )
    except (FileNotFoundError, PermissionError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    json_text = render_json(report)
    md_text = render_markdown(report)

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json_text, encoding="utf-8")
    if args.markdown_out is not None:
        args.markdown_out.parent.mkdir(parents=True, exist_ok=True)
        args.markdown_out.write_text(md_text, encoding="utf-8")

    if args.format == "json":
        print(json_text, end="")
    else:
        print(md_text, end="")

    return 1 if report["summary"]["regressions"] > 0 else 0


if __name__ == "__main__":
    sys.exit(main())
