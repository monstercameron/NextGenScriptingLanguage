#!/usr/bin/env python3
"""Render and validate the replacement-gate ledger and embedded challenge summary."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LEDGER = ROOT / "docs" / "replacement-gates.json"
PAGE = ROOT / "docs" / "replacement-challenge.md"
START = "<!-- replacement-gates:generated:start -->"
END = "<!-- replacement-gates:generated:end -->"
VALID_STATUSES = {"passed", "partial", "not_implemented", "not_measured"}
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")


def current_release(root: Path = ROOT) -> str:
    text = (root / "Cargo.toml").read_text(encoding="utf-8")
    in_package = False
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            in_package = stripped == "[package]"
            continue
        if in_package:
            match = re.match(r'^version\s*=\s*"([^"]+)"', stripped)
            if match:
                return match.group(1)
    match = re.search(r'^version\s*=\s*"([^"]+)"', text, re.MULTILINE)
    if not match:
        raise ValueError("package version is missing from Cargo.toml")
    return match.group(1)


def current_commit(root: Path = ROOT) -> str:
    return subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=root, text=True
    ).strip()


def count_bundled_manifests(root: Path = ROOT) -> int:
    index_path = root / "src" / "bundled_manifests" / "index.rs"
    if not index_path.is_file():
        return 0
    text = index_path.read_text(encoding="utf-8")
    match = re.search(r"static\s+ENTRIES:\s*\[BundledEntry;\s*(\d+)\]", text)
    if match:
        return int(match.group(1))
    return len(re.findall(r'\bfile:\s*"[^"]+\.json"', text))


def manifest_backend(data: dict) -> str:
    contract = data.get("contract")
    if isinstance(contract, dict) and isinstance(contract.get("backend"), str):
        return contract["backend"]
    if "builtin" in data:
        return "builtin"
    return "unspecified"


def collect_metrics(root: Path = ROOT) -> dict:
    manifests_dir = root / "manifests"
    top_level_manifests = (
        sorted(p for p in manifests_dir.glob("*.json") if p.is_file())
        if manifests_dir.is_dir()
        else []
    )
    descriptors_dir = manifests_dir / "descriptors"
    descriptor_count = (
        sum(1 for p in descriptors_dir.glob("*.json") if p.is_file())
        if descriptors_dir.is_dir()
        else 0
    )

    backends: Counter[str] = Counter()
    for manifest_path in top_level_manifests:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
        backends[manifest_backend(data)] += 1

    fuzz_dir = root / "fuzz" / "fuzz_targets"
    fuzz_target_count = (
        sum(1 for p in fuzz_dir.iterdir() if p.is_file() and p.suffix == ".rs")
        if fuzz_dir.is_dir()
        else 0
    )

    omarchy_dir = root / "examples" / "omarchy-ports"
    omarchy_top_level = 0
    omarchy_cases = 0
    omarchy_total = 0
    if omarchy_dir.is_dir():
        omarchy_total = sum(1 for p in omarchy_dir.rglob("*.program") if p.is_file())
        omarchy_top_level = sum(
            1 for p in omarchy_dir.iterdir() if p.is_file() and p.suffix == ".program"
        )
        omarchy_cases = sum(
            1
            for p in omarchy_dir.iterdir()
            if p.is_dir() and (p / "port.program").is_file()
        )

    tests_dir = root / "tests"
    rust_tests = 0
    python_tests = 0
    if tests_dir.is_dir():
        for entry in tests_dir.iterdir():
            if not entry.is_file():
                continue
            if entry.suffix == ".rs":
                rust_tests += 1
            elif entry.suffix == ".py":
                python_tests += 1

    return {
        "cargo_version": current_release(root),
        "manifest_count": len(top_level_manifests),
        "manifest_descriptor_count": descriptor_count,
        "bundled_manifest_count": count_bundled_manifests(root),
        "manifest_backends": {key: backends[key] for key in sorted(backends)},
        "fuzz_target_count": fuzz_target_count,
        "omarchy_port_count": omarchy_total,
        "omarchy_port_top_level_count": omarchy_top_level,
        "omarchy_port_case_count": omarchy_cases,
        "test_suite_file_count": rust_tests + python_tests,
        "rust_test_file_count": rust_tests,
        "python_test_file_count": python_tests,
    }


def format_backends(backends: dict[str, int]) -> str:
    return ", ".join(f"`{name}`: {count}" for name, count in sorted(backends.items()))


def metrics_table(metrics: dict) -> list[str]:
    return [
        "| Live repository metric | Value |",
        "| --- | --- |",
        f"| `Cargo.toml` version | `{metrics['cargo_version']}` |",
        (
            f"| Manifests (`manifests/*.json`) | {metrics['manifest_count']} "
            f"(+ {metrics['manifest_descriptor_count']} in `manifests/descriptors/`) |"
        ),
        f"| Bundled manifests (`src/bundled_manifests/index.rs`) | {metrics['bundled_manifest_count']} |",
        f"| Manifest backends (`contract.backend`) | {format_backends(metrics['manifest_backends'])} |",
        f"| Fuzz targets (`fuzz/fuzz_targets/*.rs`) | {metrics['fuzz_target_count']} |",
        (
            f"| Omarchy port `.program` files (`examples/omarchy-ports/`) | "
            f"{metrics['omarchy_port_count']} "
            f"({metrics['omarchy_port_top_level_count']} top-level, "
            f"{metrics['omarchy_port_case_count']} case directories) |"
        ),
        (
            f"| Test suite files (`tests/*.rs`, `tests/*.py`) | "
            f"{metrics['test_suite_file_count']} "
            f"({metrics['rust_test_file_count']} Rust, {metrics['python_test_file_count']} Python) |"
        ),
    ]


def table(ledger: dict) -> str:
    lines = [
        f"**Ledger snapshot:** Execute `{ledger['release']}` at `{ledger['commit']}`.",
        "",
    ]
    if "metrics" in ledger:
        lines.extend(metrics_table(ledger["metrics"]))
        lines.append("")
    lines.extend(
        [
            "| Gate | Requirement | Status | Evidence and remaining work |",
            "| --- | --- | --- | --- |",
        ]
    )
    for gate in ledger["gates"]:
        evidence = gate["evidence_and_gap"].replace("|", "\\|").replace("\n", " ")
        status = gate["status"].replace("_", " ").title()
        lines.append(
            f"| {gate['id']} · {gate['priority']} | {gate['requirement']} | {status} | {evidence} |"
        )
    return "\n".join(lines)


def render(ledger: dict, page: str) -> str:
    if page.count(START) != 1 or page.count(END) != 1:
        raise ValueError("challenge page must contain one generated-summary marker pair")
    before, rest = page.split(START, 1)
    _, after = rest.split(END, 1)
    return f"{before}{START}\n{table(ledger)}\n{END}{after}"


def validate_ledger(
    ledger: dict, *, release: str, metrics: dict
) -> list[str]:
    errors: list[str] = []
    if ledger.get("release") != release:
        errors.append(
            f"replacement ledger release is stale ({ledger.get('release')!r} != {release!r}); "
            "run tools/replacement_gates.py --update"
        )
    if not COMMIT_RE.fullmatch(str(ledger.get("commit", ""))):
        errors.append(
            "replacement ledger must name a full source commit; "
            "run tools/replacement_gates.py --update"
        )
    if ledger.get("metrics") != metrics:
        errors.append(
            "replacement ledger metrics are stale; run tools/replacement_gates.py --update"
        )
    gates = ledger.get("gates", [])
    for gate in gates:
        status = gate.get("status")
        if status not in VALID_STATUSES:
            errors.append(
                f"gate {gate.get('id')} has invalid status {status!r}"
            )
    if ledger.get("full_replacement_claim_allowed") and any(
        gate.get("status") != "passed" for gate in gates
    ):
        errors.append(
            "full_replacement_claim_allowed cannot be true while any gate is not passed"
        )
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--update",
        "--write",
        dest="update",
        action="store_true",
        help="refresh ledger release, commit, live repo metrics, and challenge page",
    )
    mode.add_argument(
        "--check",
        action="store_true",
        help="verify ledger matches live repo state and rendered challenge page (default)",
    )
    args = parser.parse_args(argv)

    ledger = json.loads(LEDGER.read_text(encoding="utf-8"))
    release = current_release()
    metrics = collect_metrics()

    if args.update:
        ledger["release"] = release
        ledger["commit"] = current_commit()
        ledger["metrics"] = metrics
        LEDGER.write_text(
            json.dumps(ledger, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )
        page = PAGE.read_text(encoding="utf-8")
        PAGE.write_text(render(ledger, page), encoding="utf-8")
        return 0

    errors = validate_ledger(ledger, release=release, metrics=metrics)
    if errors:
        for error in errors:
            print(error, file=sys.stderr)
        return 1

    page = PAGE.read_text(encoding="utf-8")
    generated = render(ledger, page)
    if generated != page:
        print(
            "replacement challenge summary disagrees with replacement-gates.json; "
            "run tools/replacement_gates.py --update",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
