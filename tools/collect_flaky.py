#!/usr/bin/env python3
"""Aggregate nextest JUnit reports from repeated runs and report every test that failed.

Each run writes one JUnit file (target/nextest/flaky/junit.xml). The nightly flake job
downloads them into one directory per run, then calls this script. A test is reported when
it failed in at least one run. It is `flaky` when it also passed in some run, and `failing`
when it failed in every run that executed it. The failure messages and captured output are
kept, so a report names the test, the runs it failed in, and what it printed.

Usage:
  python3 tools/collect_flaky.py REPORT_DIR [--json OUT] [--summary FILE] [--markdown-out FILE]
  python3 tools/collect_flaky.py --sleep-audit DIR [--json OUT] [--markdown-out FILE]

Exit status is 1 when any test failed in any run, and 0 otherwise. A run whose JUnit file is
missing is listed, because a run that never produced a report hides its results.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import xml.etree.ElementTree as ET  # Reads only reports nextest wrote in the same workflow run.
from collections import defaultdict
from pathlib import Path

OUTPUT_LIMIT = 4000
SLEEP_CALL_RE = re.compile(r"\b(?:std::)?thread::sleep\s*\(")
DURATION_RE = re.compile(r"Duration::from_(millis|secs|micros|nanos)\s*\(\s*([^)]+?)\s*\)")


def run_label(path: Path, root: Path) -> str:
    """The run is the first directory under the report root, such as junit-ubuntu-24.04-7."""
    relative = path.relative_to(root)
    return relative.parts[0] if len(relative.parts) > 1 else relative.stem


def testcase_outcome(case: ET.Element) -> tuple[str, str]:
    """Return (status, detail) for one testcase element."""
    for child in case:
        tag = child.tag
        if tag in ("failure", "error"):
            message = child.get("message") or ""
            body = (child.text or "").strip()
            return "failed", "\n".join(part for part in (message, body) if part)
        if tag == "skipped":
            return "skipped", ""
    return "passed", ""


def captured_output(case: ET.Element) -> str:
    parts = []
    for child in case:
        if child.tag in ("system-out", "system-err") and child.text:
            parts.append(f"[{child.tag}]\n{child.text.strip()}")
    return "\n".join(parts)


def os_label(run: str) -> str:
    return re.sub(r"-\d+$", "", run)


def collect(
    root: Path, expected_os: list[str] | None = None, expected_runs: int | None = None
) -> tuple[dict, list[str], list[str], list[str]]:
    reports = sorted(root.rglob("*.xml"))
    runs = sorted({run_label(path, root) for path in reports})
    tests: dict[str, dict] = defaultdict(
        lambda: {"passed": 0, "failed": 0, "failed_runs": [], "message": "", "output": "", "by_os": {}}
    )
    errors: list[str] = []
    for path in reports:
        run = run_label(path, root)
        try:
            tree = ET.parse(path)
        except ET.ParseError as error:
            errors.append(f"{path}: unreadable JUnit XML ({error})")
            continue
        for case in tree.iter("testcase"):
            name = f"{case.get('classname', '')} {case.get('name', '')}".strip()
            status, detail = testcase_outcome(case)
            entry = tests[name]
            platform = entry["by_os"].setdefault(
                os_label(run), {"passed": 0, "failed": 0}
            )
            if status == "passed":
                entry["passed"] += 1
                platform["passed"] += 1
            elif status == "failed":
                entry["failed"] += 1
                platform["failed"] += 1
                entry["failed_runs"].append(run)
                if not entry["message"]:
                    entry["message"] = detail[:OUTPUT_LIMIT]
                    entry["output"] = captured_output(case)[:OUTPUT_LIMIT]
    missing = []
    if expected_os is not None and expected_runs is not None:
        seen = set(runs)
        missing = [
            f"junit-{platform}-{number}"
            for platform in expected_os
            for number in range(1, expected_runs + 1)
            if f"junit-{platform}-{number}" not in seen
        ]
    return tests, runs, errors, missing


def classify(entry: dict) -> str:
    if entry["failed"] == 0:
        return "passed"
    platforms = entry.get("by_os", {})
    if any(counts["failed"] and not counts["passed"] for counts in platforms.values()):
        return "failing"
    return "flaky" if entry["passed"] > 0 else "failing"


def classify_platform(counts: dict) -> str:
    if counts["failed"] == 0:
        return "passed"
    return "flaky" if counts["passed"] else "failing"


def flake_rate(counts: dict) -> float:
    total = counts["passed"] + counts["failed"]
    return round(counts["failed"] / total, 4) if total else 0.0


def format_rate(rate: float) -> str:
    return f"{rate * 100:.1f}%"


def summarize_os(tests: dict) -> dict[str, dict]:
    totals: dict[str, dict] = {}
    for entry in tests.values():
        for platform, counts in entry.get("by_os", {}).items():
            bucket = totals.setdefault(
                platform,
                {
                    "passed": 0,
                    "failed": 0,
                    "passed_tests": 0,
                    "flaky_tests": 0,
                    "failing_tests": 0,
                },
            )
            bucket["passed"] += counts["passed"]
            bucket["failed"] += counts["failed"]
            status = classify_platform(counts)
            bucket[f"{status}_tests"] += 1
    result: dict[str, dict] = {}
    for platform in sorted(totals):
        bucket = totals[platform]
        if bucket["failing_tests"] > 0:
            status = "failing"
        elif bucket["flaky_tests"] > 0:
            status = "flaky"
        else:
            status = "passed"
        result[platform] = {
            **bucket,
            "total": bucket["passed"] + bucket["failed"],
            "flake_rate": flake_rate(bucket),
            "status": status,
        }
    return result


def _strip_rust_comments(line: str, in_block_comment: bool) -> tuple[str, bool]:
    """Strip Rust line and block comments while preserving string literals."""
    out: list[str] = []
    i = 0
    length = len(line)
    in_string = False
    while i < length:
        if in_block_comment:
            end = line.find("*/", i)
            if end == -1:
                return "".join(out), True
            in_block_comment = False
            i = end + 2
            continue
        ch = line[i]
        if in_string:
            out.append(ch)
            if ch == "\\" and i + 1 < length:
                out.append(line[i + 1])
                i += 2
                continue
            if ch == '"':
                in_string = False
            i += 1
            continue
        if ch == '"':
            in_string = True
            out.append(ch)
            i += 1
            continue
        if line.startswith("//", i):
            break
        if line.startswith("/*", i):
            in_block_comment = True
            i += 2
            continue
        out.append(ch)
        i += 1
    return "".join(out), in_block_comment


def audit_sleeps(directory: Path) -> dict:
    """Inventory `thread::sleep` calls in Rust files under `directory`."""
    entries: list[dict] = []
    files_seen: set[str] = set()
    for path in sorted(directory.rglob("*.rs")):
        rel = path.relative_to(directory).as_posix()
        in_block_comment = False
        text = path.read_text(encoding="utf-8", errors="replace")
        for line_no, raw_line in enumerate(text.splitlines(), start=1):
            code, in_block_comment = _strip_rust_comments(raw_line, in_block_comment)
            if not SLEEP_CALL_RE.search(code):
                continue
            duration_match = DURATION_RE.search(code)
            duration = (
                f"{duration_match.group(2)} {duration_match.group(1)}"
                if duration_match
                else None
            )
            entries.append(
                {
                    "file": rel,
                    "line": line_no,
                    "duration": duration,
                    "text": raw_line.strip(),
                }
            )
            files_seen.add(rel)
    return {
        "directory": directory.as_posix(),
        "total_calls": len(entries),
        "files_with_sleeps": len(files_seen),
        "entries": entries,
    }


def sleep_audit_markdown(audit: dict, heading: str = "## Sleep audit") -> str:
    lines = [
        heading,
        "",
        f"Directory: `{audit['directory']}`. "
        f"`thread::sleep` calls: {audit['total_calls']} across {audit['files_with_sleeps']} file(s).",
        "",
    ]
    if not audit["entries"]:
        lines.append("No `thread::sleep` calls found.")
        return "\n".join(lines) + "\n"
    by_file: dict[str, int] = defaultdict(int)
    for entry in audit["entries"]:
        by_file[entry["file"]] += 1
    lines += [
        "| File | Calls |",
        "| --- | ---: |",
    ]
    for rel, count in sorted(by_file.items(), key=lambda item: (-item[1], item[0])):
        lines.append(f"| `{rel}` | {count} |")
    lines += [
        "",
        "<details><summary>All `thread::sleep` locations</summary>",
        "",
        "| Location | Duration | Code |",
        "| --- | --- | --- |",
    ]
    for entry in audit["entries"]:
        duration = entry["duration"] or "dynamic"
        snippet = entry["text"].replace("|", "\\|")
        lines.append(f"| `{entry['file']}:{entry['line']}` | `{duration}` | `{snippet}` |")
    lines += ["", "</details>", ""]
    return "\n".join(lines)


def build_json_report(
    tests: dict,
    runs: list[str],
    errors: list[str],
    missing: list[str],
    sleep_audit: dict | None = None,
) -> dict:
    statuses = [classify(entry) for entry in tests.values()]
    document: dict = {
        "runs": runs,
        "missing_reports": missing,
        "errors": errors,
        "summary": {
            "total_tests": len(tests),
            "passed_tests": statuses.count("passed"),
            "flaky_tests": statuses.count("flaky"),
            "failing_tests": statuses.count("failing"),
            "by_os": summarize_os(tests),
        },
        "tests": {
            name: {
                **entry,
                "status": classify(entry),
                "flake_rate": flake_rate(entry),
                "by_os": {
                    platform: {
                        **counts,
                        "status": classify_platform(counts),
                        "flake_rate": flake_rate(counts),
                    }
                    for platform, counts in sorted(entry.get("by_os", {}).items())
                },
            }
            for name, entry in sorted(tests.items())
            if entry["failed"]
        },
    }
    if sleep_audit is not None:
        document["sleep_audit"] = sleep_audit
    return document


def summary_markdown(
    tests: dict,
    runs: list[str],
    errors: list[str],
    missing: list[str] | None = None,
    sleep_audit: dict | None = None,
) -> str:
    missing = missing or []
    failed = {name: entry for name, entry in tests.items() if entry["failed"]}
    statuses = [classify(entry) for entry in tests.values()]
    passed_count = statuses.count("passed")
    flaky_count = statuses.count("flaky")
    failing_count = statuses.count("failing")
    lines = [
        "# Flaky test detection",
        "",
        f"Runs with reports: {len(runs)}. Tests seen: {len(tests)} "
        f"({passed_count} passed, {flaky_count} flaky, {failing_count} failing). "
        f"Tests that failed in at least one run: {len(failed)}.",
        "",
    ]
    os_summary = summarize_os(tests)
    if os_summary:
        lines += [
            "## Per-OS summary",
            "",
            "| OS | Status | Passed | Failed | Flake rate | Flaky tests | Failing tests |",
            "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
        ]
        for platform, bucket in os_summary.items():
            lines.append(
                f"| `{platform}` | **{bucket['status']}** | {bucket['passed']} | "
                f"{bucket['failed']} | {format_rate(bucket['flake_rate'])} | "
                f"{bucket['flaky_tests']} | {bucket['failing_tests']} |"
            )
        lines.append("")
    if errors:
        lines += ["## Unreadable reports", ""] + [f"- {error}" for error in errors] + [""]
    if missing:
        lines += ["## Missing reports", ""] + [f"- {run}" for run in missing] + [""]
    if not failed:
        lines.append("No test failed in any run with a report.")
    else:
        for name, entry in sorted(failed.items(), key=lambda item: (classify(item[1]), item[0])):
            failing_platforms = [
                platform
                for platform, counts in sorted(entry.get("by_os", {}).items())
                if classify_platform(counts) == "failing"
            ]
            platform_note = f" on {', '.join(failing_platforms)}" if failing_platforms else ""
            os_breakdown = ", ".join(
                f"{platform}: {classify_platform(counts)} "
                f"({format_rate(flake_rate(counts))}, {counts['failed']}/{counts['passed'] + counts['failed']})"
                for platform, counts in sorted(entry.get("by_os", {}).items())
            )
            lines += [
                f"## {name}",
                "",
                f"- Status: **{classify(entry)}**{platform_note} ({entry['failed']} failed, "
                f"{entry['passed']} passed, flake rate {format_rate(flake_rate(entry))})",
            ]
            if os_breakdown:
                lines.append(f"- By OS: {os_breakdown}")
            lines += [
                f"- Failed in: {', '.join(sorted(set(entry['failed_runs'])))}",
                "",
                "```text",
                entry["message"] or "(no failure message)",
                "```",
            ]
            if entry["output"]:
                lines += [
                    "",
                    "<details><summary>Captured output</summary>",
                    "",
                    "```text",
                    entry["output"],
                    "```",
                    "",
                    "</details>",
                ]
            lines.append("")
    if sleep_audit is not None:
        if lines[-1] != "":
            lines.append("")
        lines.append(sleep_audit_markdown(sleep_audit).rstrip("\n"))
    return "\n".join(lines) + "\n"


def _write_markdown(markdown: str, summary_path: Path | None, markdown_out: Path | None) -> None:
    if summary_path:
        summary_path.parent.mkdir(parents=True, exist_ok=True)
        with summary_path.open("a", encoding="utf-8") as handle:
            handle.write(markdown)
    if markdown_out:
        markdown_out.parent.mkdir(parents=True, exist_ok=True)
        markdown_out.write_text(markdown, encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("report_dir", nargs="?", type=Path)
    parser.add_argument("--json", type=Path, help="write the full report as JSON")
    parser.add_argument("--summary", type=Path, help="append the Markdown summary (e.g. $GITHUB_STEP_SUMMARY)")
    parser.add_argument("--markdown-out", type=Path, help="write the Markdown summary to a file")
    parser.add_argument("--expect-runs", type=int, help="expected number of reports per OS")
    parser.add_argument("--expect-os", action="append", help="expected OS label; repeat per platform")
    parser.add_argument("--sleep-audit", type=Path, help="inventory thread::sleep calls under a directory")
    args = parser.parse_args(argv)
    if args.report_dir is None and args.sleep_audit is None:
        parser.error("report_dir or --sleep-audit is required")
    if (args.expect_runs is None) != (args.expect_os is None):
        parser.error("--expect-runs and --expect-os must be supplied together")
    sleep_audit = None
    if args.sleep_audit is not None:
        if not args.sleep_audit.is_dir():
            print(f"no sleep audit directory at {args.sleep_audit}", file=sys.stderr)
            return 2
        sleep_audit = audit_sleeps(args.sleep_audit)
    if args.report_dir is None:
        markdown = sleep_audit_markdown(sleep_audit, heading="# Sleep audit")
        sys.stdout.write(markdown)
        _write_markdown(markdown, args.summary, args.markdown_out)
        if args.json:
            args.json.parent.mkdir(parents=True, exist_ok=True)
            args.json.write_text(json.dumps(sleep_audit, indent=2), encoding="utf-8")
        return 0
    if not args.report_dir.is_dir():
        print(f"no report directory at {args.report_dir}", file=sys.stderr)
        return 2
    tests, runs, errors, missing = collect(args.report_dir, args.expect_os, args.expect_runs)
    markdown = summary_markdown(tests, runs, errors, missing, sleep_audit=sleep_audit)
    sys.stdout.write(markdown)
    _write_markdown(markdown, args.summary, args.markdown_out)
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        document = build_json_report(tests, runs, errors, missing, sleep_audit=sleep_audit)
        args.json.write_text(json.dumps(document, indent=2), encoding="utf-8")
    failed = any(entry["failed"] for entry in tests.values())
    return 1 if failed or errors or missing else 0


if __name__ == "__main__":
    sys.exit(main())
