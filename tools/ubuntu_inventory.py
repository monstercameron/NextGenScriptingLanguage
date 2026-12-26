#!/usr/bin/env python3
"""Inventory a directory of Ubuntu scripts for the Ubuntu target corpus (#415).

Walks a directory tree (for example an extracted copy of /etc/update-motd.d/,
/etc/cron.daily/ or an unpacked package's maintainer scripts) and writes one
record per regular file: its path relative to the root, SHA-256, size in bytes,
the interpreter named by the shebang, and the sorted list of lexical signals
found in its text. Signals are regex hits for commands Ubuntu admin scripts
commonly use (apt, dpkg, snap, systemctl) and for shell constructs that map to
Execute features (heredocs, traps, command substitution, pipelines).

The output is deterministic: paths are sorted, keys are sorted, and no
timestamps or absolute paths are written, so two runs over the same tree give
byte-identical JSON. Symlinks are skipped so the walk cannot leave the root.
Pinning the real Ubuntu 24.04 file hashes and package versions still needs an
Ubuntu host; this tool both measures local script trees and validates/reports
the spec-pinned Ubuntu target corpus in docs/ubuntu-inventory.json. Standard
library only.

Usage:
  python tools/ubuntu_inventory.py --root DIR [--json PATH]
  python tools/ubuntu_inventory.py --check [PATH] [--manifests DIR]
  python tools/ubuntu_inventory.py --markdown [PATH]
"""

from __future__ import annotations

import argparse
import glob
import hashlib
import json
import os
import re
import sys

SCHEMA_VERSION = 1
CORPUS_FORMAT = "ubuntu-target-corpus"
CORPUS_SCHEMA_VERSION = 1
DEFAULT_INVENTORY_PATH = os.path.join("docs", "ubuntu-inventory.json")
DEFAULT_MANIFESTS_DIR = "manifests"

VALID_SURFACES = ("desktop", "server", "shared")
VALID_DIALECTS = ("bash", "dash")
VALID_READINESS = ("blocked", "partial", "ready")
VALID_EXECUTION_STATUS = ("unexecuted", "verified")
HEX_SHA256 = re.compile(r"^[0-9a-f]{64}$")

REQUIRED_TARGET_FIELDS = (
    "id",
    "path",
    "family",
    "surface",
    "source_package",
    "shell_dialect",
    "first_sample",
    "porting_readiness",
    "execution_status",
    "sha256",
    "package_version",
    "required_applets",
    "missing_capabilities",
    "signals",
    "summary",
)

# Signal name -> pattern. Command names must not be part of a longer word or path
# segment, so "apt" does not match "aptitude" and "snap" does not match "snapshot".
SIGNALS = {
    "apt": re.compile(r"(?<![\w.-])apt(?![\w.-])"),
    "apt-get": re.compile(r"(?<![\w.-])apt-get(?![\w.-])"),
    "dpkg": re.compile(r"(?<![\w.-])dpkg(?![\w.-])"),
    "snap": re.compile(r"(?<![\w.-])snap(?![\w.-])"),
    "systemctl": re.compile(r"(?<![\w.-])systemctl(?![\w.-])"),
    "heredoc": re.compile(r"<<-?\s*['\"]?[A-Za-z_]\w*"),
    "trap": re.compile(r"(?<![\w.-])trap(?![\w.-])"),
    "command_substitution": re.compile(r"\$\(|`"),
    "pipeline": re.compile(r"\|(?!\|)"),
}

SHEBANG_INTERPRETER = re.compile(r"^#!\s*(?:/usr/bin/env\s+)?(\S+)")


def sha256_of(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def shebang_of(text: str) -> str | None:
    """Return the interpreter named on the first line, or None."""
    first = text.split("\n", 1)[0].rstrip("\r")
    if not first.startswith("#!"):
        return None
    match = SHEBANG_INTERPRETER.match(first)
    if match is None:
        return None
    return os.path.basename(match.group(1))


def signals_of(text: str) -> list[str]:
    """Return the sorted names of every signal whose pattern matches the text."""
    return sorted(name for name, pattern in SIGNALS.items() if pattern.search(text))


def inventory_file(root: str, path: str) -> dict:
    with open(path, "rb") as handle:
        data = handle.read()
    text = data.decode("utf-8", errors="replace")
    return {
        "path": os.path.relpath(path, root).replace(os.sep, "/"),
        "sha256": sha256_of(data),
        "size": len(data),
        "shebang": shebang_of(text),
        "signals": signals_of(text),
    }


def walk(root: str) -> list[dict]:
    """Return one record per regular, non-symlink file under root, sorted by path."""
    records = []
    for directory, subdirs, files in os.walk(root, followlinks=False):
        subdirs.sort()
        for name in files:
            path = os.path.join(directory, name)
            if os.path.islink(path) or not os.path.isfile(path):
                continue
            records.append(inventory_file(root, path))
    records.sort(key=lambda record: record["path"])
    return records


def build_inventory(root: str) -> dict:
    files = walk(root)
    return {"schema": SCHEMA_VERSION, "count": len(files), "files": files}


def render(inventory: dict) -> str:
    return json.dumps(inventory, indent=2, sort_keys=True) + "\n"


def load_manifest_names(manifests_dir: str = DEFAULT_MANIFESTS_DIR) -> set[str]:
    """Return every applet name declared across manifests/*.json."""
    names: set[str] = set()
    for path in sorted(glob.glob(os.path.join(manifests_dir, "*.json"))):
        with open(path, encoding="utf-8") as handle:
            data = json.load(handle)
        name = data.get("name")
        if isinstance(name, str) and name:
            names.add(name)
    return names


def _is_sorted_unique_str_list(value: object) -> bool:
    if not isinstance(value, list) or not all(isinstance(item, str) and item for item in value):
        return False
    return value == sorted(set(value))


def verify_inventory(
    path: str = DEFAULT_INVENTORY_PATH,
    manifests_dir: str | None = DEFAULT_MANIFESTS_DIR,
) -> list[str]:
    """Validate a curated Ubuntu target corpus JSON file.

    Returns a list of error strings; an empty list means the inventory is valid.
    """
    errors: list[str] = []
    if not os.path.isfile(path):
        return [f"inventory file not found: {path}"]

    try:
        with open(path, encoding="utf-8") as handle:
            inv = json.load(handle)
    except (OSError, json.JSONDecodeError) as exc:
        return [f"failed to parse JSON {path}: {exc}"]

    if not isinstance(inv, dict):
        return ["top-level inventory value must be a JSON object"]

    if inv.get("format") != CORPUS_FORMAT:
        errors.append(f"format must be {CORPUS_FORMAT!r}, got {inv.get('format')!r}")
    if inv.get("schema") != CORPUS_SCHEMA_VERSION:
        errors.append(f"schema must be {CORPUS_SCHEMA_VERSION}, got {inv.get('schema')!r}")
    for key in ("release", "codename", "status"):
        val = inv.get(key)
        if not isinstance(val, str) or not val:
            errors.append(f"missing or empty top-level field: {key}")

    provenance = inv.get("provenance")
    if not isinstance(provenance, dict):
        errors.append("provenance must be a JSON object")
        provenance = {}
    else:
        for pkey in ("method", "live_container_verified", "sha256_populated", "case_json_ports_completed", "target_sample_size"):
            if pkey not in provenance:
                errors.append(f"provenance missing required field: {pkey}")

    targets = inv.get("targets")
    if not isinstance(targets, list) or not targets:
        errors.append("targets must be a non-empty list")
        return errors

    if inv.get("count") != len(targets):
        errors.append(f"count ({inv.get('count')!r}) does not match len(targets) ({len(targets)})")

    manifest_names: set[str] | None = None
    if manifests_dir and os.path.isdir(manifests_dir):
        manifest_names = load_manifest_names(manifests_dir)

    seen_ids: set[str] = set()
    seen_paths: set[str] = set()
    ids: list[str] = []
    verified_count = 0
    sha_count = 0
    first_sample_count = 0

    for idx, target in enumerate(targets):
        label = f"targets[{idx}]"
        if not isinstance(target, dict):
            errors.append(f"{label}: entry must be a JSON object")
            continue

        missing_fields = [field for field in REQUIRED_TARGET_FIELDS if field not in target]
        if missing_fields:
            errors.append(f"{label}: missing fields: {', '.join(missing_fields)}")
            continue

        tid = target["id"]
        tpath = target["path"]
        label = f"target {tid!r}" if isinstance(tid, str) and tid else label

        if not isinstance(tid, str) or not tid:
            errors.append(f"{label}: id must be a non-empty string")
        elif tid in seen_ids:
            errors.append(f"{label}: duplicate id")
        else:
            seen_ids.add(tid)
            ids.append(tid)

        if not isinstance(tpath, str) or not tpath.startswith("/") or ".." in tpath.split("/") or "//" in tpath:
            errors.append(f"{label}: path must be a canonical absolute Ubuntu path, got {tpath!r}")
        elif tpath in seen_paths:
            errors.append(f"{label}: duplicate path {tpath!r}")
        else:
            seen_paths.add(tpath)

        for skey in ("family", "source_package", "summary"):
            if not isinstance(target[skey], str) or not target[skey].strip():
                errors.append(f"{label}: {skey} must be a non-empty string")

        if target["surface"] not in VALID_SURFACES:
            errors.append(f"{label}: invalid surface {target['surface']!r}")
        if target["shell_dialect"] not in VALID_DIALECTS:
            errors.append(f"{label}: invalid shell_dialect {target['shell_dialect']!r}")
        if target["porting_readiness"] not in VALID_READINESS:
            errors.append(f"{label}: invalid porting_readiness {target['porting_readiness']!r}")
        if target["execution_status"] not in VALID_EXECUTION_STATUS:
            errors.append(f"{label}: invalid execution_status {target['execution_status']!r}")
        if not isinstance(target["first_sample"], bool):
            errors.append(f"{label}: first_sample must be a boolean")
        elif target["first_sample"]:
            first_sample_count += 1

        if target["execution_status"] == "unexecuted":
            if target["sha256"] is not None:
                errors.append(f"{label}: unexecuted target must have sha256=null")
            if target["package_version"] is not None:
                errors.append(f"{label}: unexecuted target must have package_version=null")
        elif target["execution_status"] == "verified":
            verified_count += 1
            if not isinstance(target["sha256"], str) or not HEX_SHA256.match(target["sha256"]):
                errors.append(f"{label}: verified target must have 64-char lowercase hex sha256")
            if not isinstance(target["package_version"], str) or not target["package_version"].strip():
                errors.append(f"{label}: verified target must have non-empty package_version")

        if target["sha256"] is not None:
            sha_count += 1

        applets = target["required_applets"]
        if not _is_sorted_unique_str_list(applets):
            errors.append(f"{label}: required_applets must be a sorted deduplicated list of strings")
        elif manifest_names is not None:
            unknown = [name for name in applets if name not in manifest_names]
            if unknown:
                errors.append(f"{label}: unknown manifest applet(s): {', '.join(unknown)}")

        missing_caps = target["missing_capabilities"]
        if not _is_sorted_unique_str_list(missing_caps):
            errors.append(f"{label}: missing_capabilities must be a sorted deduplicated list of strings")
        else:
            if target["porting_readiness"] == "ready" and missing_caps:
                errors.append(f"{label}: ready target must have empty missing_capabilities")
            if target["porting_readiness"] == "blocked" and not missing_caps:
                errors.append(f"{label}: blocked target must list at least one missing_capability")

        signals = target["signals"]
        if not _is_sorted_unique_str_list(signals):
            errors.append(f"{label}: signals must be a sorted deduplicated list of strings")
        else:
            unknown_sigs = [sig for sig in signals if sig not in SIGNALS]
            if unknown_sigs:
                errors.append(f"{label}: unknown signal(s): {', '.join(unknown_sigs)}")

    if ids != sorted(ids):
        errors.append("targets must be sorted by id")

    if provenance:
        if provenance.get("target_sample_size") != first_sample_count:
            errors.append(
                f"provenance.target_sample_size ({provenance.get('target_sample_size')!r}) "
                f"does not match first_sample count ({first_sample_count})"
            )
        if provenance.get("sha256_populated") is not (sha_count > 0):
            errors.append(
                f"provenance.sha256_populated ({provenance.get('sha256_populated')!r}) "
                f"does not match populated sha256 presence ({sha_count > 0})"
            )
        if provenance.get("live_container_verified") is True and verified_count == 0:
            errors.append("provenance.live_container_verified cannot be true when 0 targets are verified")

    return errors


def summarize_inventory(inv: dict) -> dict:
    """Compute a deterministic summary of a curated Ubuntu target corpus."""
    targets = inv.get("targets", [])
    by_family: dict[str, dict[str, int]] = {}
    by_surface: dict[str, int] = {k: 0 for k in VALID_SURFACES}
    by_dialect: dict[str, int] = {k: 0 for k in VALID_DIALECTS}
    by_readiness: dict[str, int] = {k: 0 for k in VALID_READINESS}
    by_execution: dict[str, int] = {k: 0 for k in VALID_EXECUTION_STATUS}
    applet_counts: dict[str, int] = {}
    missing_counts: dict[str, int] = {}
    signal_counts: dict[str, int] = {}
    packages: set[str] = set()
    first_sample_count = 0

    for target in targets:
        family = target["family"]
        bucket = by_family.setdefault(
            family, {"total": 0, "ready": 0, "partial": 0, "blocked": 0, "first_sample": 0}
        )
        bucket["total"] += 1
        bucket[target["porting_readiness"]] += 1
        if target["first_sample"]:
            bucket["first_sample"] += 1
            first_sample_count += 1

        by_surface[target["surface"]] = by_surface.get(target["surface"], 0) + 1
        by_dialect[target["shell_dialect"]] = by_dialect.get(target["shell_dialect"], 0) + 1
        by_readiness[target["porting_readiness"]] = by_readiness.get(target["porting_readiness"], 0) + 1
        by_execution[target["execution_status"]] = by_execution.get(target["execution_status"], 0) + 1
        packages.add(target["source_package"])

        for applet in target["required_applets"]:
            applet_counts[applet] = applet_counts.get(applet, 0) + 1
        for cap in target["missing_capabilities"]:
            missing_counts[cap] = missing_counts.get(cap, 0) + 1
        for sig in target["signals"]:
            signal_counts[sig] = signal_counts.get(sig, 0) + 1

    return {
        "release": inv.get("release"),
        "codename": inv.get("codename"),
        "status": inv.get("status"),
        "total_targets": len(targets),
        "first_sample_count": first_sample_count,
        "live_verified_count": by_execution.get("verified", 0),
        "source_package_count": len(packages),
        "by_family": {k: by_family[k] for k in sorted(by_family)},
        "by_surface": {k: by_surface[k] for k in sorted(by_surface)},
        "by_dialect": {k: by_dialect[k] for k in sorted(by_dialect)},
        "by_readiness": {k: by_readiness[k] for k in sorted(by_readiness)},
        "by_execution_status": {k: by_execution[k] for k in sorted(by_execution)},
        "applet_counts": {k: applet_counts[k] for k in sorted(applet_counts)},
        "missing_capability_counts": {k: missing_counts[k] for k in sorted(missing_counts)},
        "signal_counts": {k: signal_counts[k] for k in sorted(signal_counts)},
    }


def markdown_report(inv: dict) -> str:
    """Render a deterministic Markdown report for a curated Ubuntu target corpus."""
    summary = summarize_inventory(inv)
    provenance = inv.get("provenance", {})
    lines = [
        f"# Ubuntu {summary['release']} LTS ({summary['codename']}) Target Corpus Report",
        "",
        f"- Status: `{summary['status']}`",
        f"- Targets: `{summary['total_targets']}` across `{len(summary['by_family'])}` families and `{summary['source_package_count']}` source packages",
        f"- Stratified first sample: `{summary['first_sample_count']}`",
        f"- Live Ubuntu container verified: `{summary['live_verified_count']}` / `{summary['total_targets']}` (`live_container_verified={str(bool(provenance.get('live_container_verified'))).lower()}`)",
        f"- SHA-256 populated: `{str(bool(provenance.get('sha256_populated'))).lower()}`",
        f"- Compared `case.json` ports completed: `{provenance.get('case_json_ports_completed', 0)}`",
        "",
        "## Readiness Summary",
        "",
        "| Metric | Count |",
        "| --- | ---: |",
    ]
    for key in ("ready", "partial", "blocked"):
        lines.append(f"| Readiness: `{key}` | {summary['by_readiness'].get(key, 0)} |")
    for key in ("dash", "bash"):
        lines.append(f"| Shell dialect: `{key}` | {summary['by_dialect'].get(key, 0)} |")
    for key in ("server", "desktop", "shared"):
        lines.append(f"| Surface: `{key}` | {summary['by_surface'].get(key, 0)} |")

    lines.extend([
        "",
        "## Family Breakdown",
        "",
        "| Family | Total | Ready | Partial | Blocked | First Sample |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ])
    for family, counts in summary["by_family"].items():
        lines.append(
            f"| `{family}` | {counts['total']} | {counts['ready']} | "
            f"{counts['partial']} | {counts['blocked']} | {counts['first_sample']} |"
        )

    lines.extend([
        "",
        f"## First Sample ({summary['first_sample_count']} Targets)",
        "",
        "| ID | Path | Family | Package | Dialect | Readiness |",
        "| --- | --- | --- | --- | --- | --- |",
    ])
    for target in inv.get("targets", []):
        if target.get("first_sample"):
            lines.append(
                f"| `{target['id']}` | `{target['path']}` | `{target['family']}` | "
                f"`{target['source_package']}` | `{target['shell_dialect']}` | `{target['porting_readiness']}` |"
            )

    lines.extend([
        "",
        "## Required Execute Applets",
        "",
        "| Applet | Targets |",
        "| --- | ---: |",
    ])
    for applet, count in summary["applet_counts"].items():
        lines.append(f"| `{applet}` | {count} |")

    lines.extend([
        "",
        "## Open Capability Gaps",
        "",
        "| Missing Capability | Targets |",
        "| --- | ---: |",
    ])
    for cap, count in summary["missing_capability_counts"].items():
        lines.append(f"| `{cap}` | {count} |")

    lines.append("")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--root", help="directory of scripts to inventory")
    mode.add_argument(
        "--check",
        nargs="?",
        const=DEFAULT_INVENTORY_PATH,
        metavar="PATH",
        help="validate curated Ubuntu target corpus JSON (default: docs/ubuntu-inventory.json)",
    )
    mode.add_argument(
        "--markdown",
        nargs="?",
        const=DEFAULT_INVENTORY_PATH,
        metavar="PATH",
        help="render a Markdown summary report for curated Ubuntu target corpus JSON",
    )
    parser.add_argument("--json", metavar="PATH", help="write the JSON inventory to PATH (--root mode)")
    parser.add_argument(
        "--manifests",
        default=DEFAULT_MANIFESTS_DIR,
        metavar="DIR",
        help="directory of applet manifest JSON files for --check (default: manifests)",
    )
    args = parser.parse_args(argv)

    if args.check is not None:
        errors = verify_inventory(args.check, manifests_dir=args.manifests)
        if errors:
            for error in errors:
                print(f"ubuntu_inventory: {error}", file=sys.stderr)
            return 1
        with open(args.check, encoding="utf-8") as handle:
            summary = summarize_inventory(json.load(handle))
        print(
            f"Ubuntu inventory passed: {summary['total_targets']} targets, "
            f"{len(summary['by_family'])} families, "
            f"{summary['first_sample_count']} first-sample, "
            f"{summary['live_verified_count']} live-verified."
        )
        return 0

    if args.markdown is not None:
        if not os.path.isfile(args.markdown):
            print(f"ubuntu_inventory: inventory file not found: {args.markdown}", file=sys.stderr)
            return 2
        with open(args.markdown, encoding="utf-8") as handle:
            inv = json.load(handle)
        sys.stdout.write(markdown_report(inv))
        return 0

    if not os.path.isdir(args.root):
        print(f"ubuntu_inventory: not a directory: {args.root}", file=sys.stderr)
        return 2

    inventory = build_inventory(args.root)
    text = render(inventory)
    if args.json:
        with open(args.json, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(text)
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
