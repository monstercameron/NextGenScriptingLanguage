#!/usr/bin/env python3
"""Map Omarchy upstream shell tests to the bin/ commands they exercise.

Upstream Omarchy's shell tests (test/shell.d/ and test/acceptance.d/) call commands
through Bash explicitly, for example:

  bash "$ROOT/bin/omarchy-install-app" ...

A port of such a command can only be certified by the upstream tests that call it.
This tool scans a directory of upstream test files and reports, for every bin/ command
the tests call, which files call it and how often. It also lists the bin/ files that a
test sources instead of running (`source "$ROOT/bin/NAME"`); those cannot be run
through a Bash stub and are incompatible by design.

It also discovers ported Execute `.program` commands under
`examples/omarchy-rewrites/` and `examples/omarchy-rewrites/helpers/` and maps them
to the upstream tests that exercise them.

The tool reads text only. It does not run any test, does not need the upstream
checkout to be pinned, and uses the standard library only.

Usage:
  python3 tools/omarchy_upstream_map.py test/shell.d               text table
  python3 tools/omarchy_upstream_map.py test/shell.d --json        JSON for CI
  python3 tools/omarchy_upstream_map.py test/shell.d --with-ports  include ports
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path
from typing import Any

# Files larger than this are skipped. Upstream test files are small; the cap only
# stops a stray binary from being read whole.
MAX_BYTES = 16 * 1024 * 1024

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_REWRITES_DIR = REPO_ROOT / "examples" / "omarchy-rewrites"
DEFAULT_HELPERS_DIR = DEFAULT_REWRITES_DIR / "helpers"

# bash "$ROOT/bin/NAME" and bash $ROOT/bin/NAME, with ${ROOT} accepted as well.
CALL_RE = re.compile(r'\b(?:bash|sh)\s+"?\$\{?ROOT\}?/bin/([A-Za-z0-9][A-Za-z0-9._-]*)"?')

# A line that sources a bin/ file: source "$ROOT/bin/NAME" or . "$ROOT/bin/NAME".
SOURCE_RE = re.compile(
    r'^\s*(?:source|\.)\s+"?\$\{?ROOT\}?/bin/([A-Za-z0-9][A-Za-z0-9._-]*)', re.MULTILINE
)

# Command name extraction from rewrite `.program` header comments.
# Trailing punctuation (e.g. "bin/omarchy-theme-set-browser.") is excluded.
PORT_BIN_RE = re.compile(r"\bbin/(omarchy-[A-Za-z0-9._-]*[A-Za-z0-9])")
PORT_NAME_RE = re.compile(r"\b(omarchy-[A-Za-z0-9._-]*[A-Za-z0-9])\b")

# Canonical command mappings for the repository's Omarchy rewrites.
REWRITE_COMMANDS: dict[str, str] = {
    "01-notification-time.program": "omarchy-notification-time",
    "02-theme-current.program": "omarchy-theme-current",
    "03-update-analyze-logs.program": "omarchy-update-analyze-logs",
    "04-power-present.program": "omarchy-power-present",
    "05-theme-set-browser.program": "omarchy-theme-set-browser",
    "06-default-browser.program": "omarchy-default-browser",
    "07-workspace-layout-toggle.program": "omarchy-hyprland-workspace-layout-toggle",
    "08-webapp-remove.program": "omarchy-webapp-remove",
    "09-audio-output-volume.program": "omarchy-audio-output-volume",
    "10-theme-set-vscode.program": "omarchy-theme-set-vscode",
}

# Canonical command mappings for the repository's typed zero-bash helpers.
HELPER_COMMANDS: dict[str, str] = {
    "cmd-present": "omarchy-cmd-present",
    "desktop-default-browser": "omarchy-default-browser",
    "hw-intel": "omarchy-hw-intel",
    "hw-laptop": "omarchy-hw-laptop",
    "hw-match": "omarchy-hw-match",
    "hw-nvidia": "omarchy-hw-nvidia",
    "hw-platform": "omarchy-hw-platform",
    "hw-x86": "omarchy-hw-x86",
    "power-present": "omarchy-power-present",
    "restart-required": "omarchy-restart-required",
    "state-flag": "omarchy-state",
    "state-toggle": "omarchy-toggle",
}

# Known command aliases declared alongside helper modules.
HELPER_ALIASES: dict[str, str] = {
    "omarchy-cmd-missing": "omarchy-cmd-present",
    "omarchy-toggle-enabled": "omarchy-toggle",
}


def scan_text(text: str) -> tuple[Counter[str], set[str]]:
    """Return (call counts per command, names sourced) for one file's text."""
    calls: Counter[str] = Counter(match.group(1) for match in CALL_RE.finditer(text))
    sourced = {match.group(1) for match in SOURCE_RE.finditer(text)}
    return calls, sourced


def _display_path(path: Path, base: Path = REPO_ROOT) -> str:
    """Return a repo-relative POSIX path when under `base`, else POSIX string."""
    resolved = path.resolve()
    try:
        return resolved.relative_to(base.resolve()).as_posix()
    except ValueError:
        return path.as_posix()


def extract_port_command(program_path: Path) -> str | None:
    """Infer the upstream Omarchy command name for a rewrite `.program` file."""
    known = REWRITE_COMMANDS.get(program_path.name)
    if known:
        return known
    try:
        head = program_path.read_bytes()[:4096].decode("utf-8", errors="replace")
    except OSError:
        return None
    comment_lines = [line for line in head.splitlines()[:30] if line.lstrip().startswith("#")]
    comment_text = "\n".join(comment_lines)
    match = PORT_BIN_RE.search(comment_text)
    if match:
        return match.group(1)
    match = PORT_NAME_RE.search(comment_text)
    if match:
        return match.group(1)
    return None


def discover_rewrite_ports(rewrites_dir: Path = DEFAULT_REWRITES_DIR) -> list[dict[str, Any]]:
    """Discover ported Omarchy rewrite `.program` files directly under `rewrites_dir`."""
    if not rewrites_dir.is_dir():
        return []
    entries: list[dict[str, Any]] = []
    for path in sorted(p for p in rewrites_dir.iterdir() if p.is_file() and p.suffix == ".program"):
        command = extract_port_command(path)
        if not command:
            continue
        entries.append(
            {
                "command": command,
                "kind": "rewrite",
                "name": path.stem,
                "program": _display_path(path),
                "program_path": path.resolve().as_posix(),
                "aliases": [],
                "applets": [],
                "zero_bash": False,
                "cases": None,
            }
        )
    return entries


def discover_helper_ports(helpers_dir: Path = DEFAULT_HELPERS_DIR) -> list[dict[str, Any]]:
    """Discover typed helper `.program` modules under `helpers_dir`."""
    if not helpers_dir.is_dir():
        return []
    entries: list[dict[str, Any]] = []
    for subdir in sorted(p for p in helpers_dir.iterdir() if p.is_dir()):
        program_path = subdir / "helper.program"
        if not program_path.is_file():
            candidates = sorted(p for p in subdir.iterdir() if p.is_file() and p.suffix == ".program")
            if not candidates:
                continue
            program_path = candidates[0]
        cases_path = subdir / "cases.json"
        cases_data: dict[str, Any] = {}
        has_cases = cases_path.is_file()
        if has_cases:
            try:
                parsed = json.loads(cases_path.read_text(encoding="utf-8"))
                if isinstance(parsed, dict):
                    cases_data = parsed
            except (OSError, ValueError):
                cases_data = {}
        command = cases_data.get("omarchy_command")
        if not isinstance(command, str) or not command:
            command = HELPER_COMMANDS.get(subdir.name, f"omarchy-{subdir.name}")
        raw_aliases = cases_data.get("aliases", [])
        aliases = (
            sorted({item for item in raw_aliases if isinstance(item, str) and item})
            if isinstance(raw_aliases, list)
            else []
        )
        raw_applets = cases_data.get("applets", [])
        applets = (
            sorted({item for item in raw_applets if isinstance(item, str) and item})
            if isinstance(raw_applets, list)
            else []
        )
        zero_bash = bool(cases_data.get("zero_bash", False))
        entries.append(
            {
                "command": command,
                "kind": "helper",
                "name": subdir.name,
                "program": _display_path(program_path),
                "program_path": program_path.resolve().as_posix(),
                "aliases": aliases,
                "applets": applets,
                "zero_bash": zero_bash,
                "cases": _display_path(cases_path) if has_cases else None,
            }
        )
    return entries


def discover_ports(
    rewrites_dir: Path = DEFAULT_REWRITES_DIR,
    helpers_dir: Path = DEFAULT_HELPERS_DIR,
    *,
    prefer: str = "rewrites",
) -> dict[str, dict[str, Any]]:
    """Return a sorted command-name map covering both rewrites and typed helpers.

    When both a rewrite and a helper cover the same command (for example
    `omarchy-power-present` and `omarchy-default-browser`), `prefer` chooses the
    active entry while retaining every entry in `candidates`.
    """
    if prefer not in ("rewrites", "helpers"):
        raise ValueError(f"invalid prefer value: {prefer!r} (expected 'rewrites' or 'helpers')")

    by_command: dict[str, list[dict[str, Any]]] = {}
    for entry in discover_rewrite_ports(rewrites_dir):
        by_command.setdefault(entry["command"], []).append(entry)
    for entry in discover_helper_ports(helpers_dir):
        by_command.setdefault(entry["command"], []).append(entry)

    preferred_kind = "rewrite" if prefer == "rewrites" else "helper"
    resolved: dict[str, dict[str, Any]] = {}
    for command in sorted(by_command):
        candidates = sorted(
            by_command[command],
            key=lambda item: (0 if item["kind"] == preferred_kind else 1, item["program"]),
        )
        chosen = candidates[0]
        aliases = sorted({alias for item in candidates for alias in item["aliases"]})
        resolved[command] = {
            "command": command,
            "kind": chosen["kind"],
            "name": chosen["name"],
            "program": chosen["program"],
            "program_path": chosen["program_path"],
            "aliases": aliases,
            "applets": chosen["applets"],
            "zero_bash": chosen["zero_bash"],
            "cases": chosen["cases"],
            "candidates": [
                {
                    "kind": item["kind"],
                    "name": item["name"],
                    "program": item["program"],
                    "zero_bash": item["zero_bash"],
                }
                for item in candidates
            ],
        }
    return resolved


def map_upstream(test_root: Path) -> dict[str, Any]:
    """Scan every regular file under test_root and build the command-to-test map.

    Paths in the result are relative to test_root, in POSIX form.
    """
    commands: dict[str, dict[str, int]] = {}
    sourced: dict[str, set[str]] = {}
    files_scanned = 0
    for path in sorted(p for p in test_root.rglob("*") if p.is_file()):
        try:
            if path.stat().st_size > MAX_BYTES:
                continue
            text = path.read_bytes().decode("utf-8", errors="replace")
        except OSError:
            continue
        files_scanned += 1
        rel = path.relative_to(test_root).as_posix()
        calls, names = scan_text(text)
        for name, count in calls.items():
            commands.setdefault(name, {})[rel] = count
        for name in names:
            sourced.setdefault(name, set()).add(rel)
    return {
        "test_root": test_root.as_posix(),
        "files_scanned": files_scanned,
        "commands": {
            name: {
                "total_calls": sum(files.values()),
                "files": dict(sorted(files.items())),
            }
            for name, files in sorted(commands.items())
        },
        "sourced": {name: sorted(files) for name, files in sorted(sourced.items())},
    }


def attach_ports(
    upstream_map: dict[str, Any],
    ports: dict[str, dict[str, Any]],
) -> dict[str, Any]:
    """Return a copy of `upstream_map` enriched with port and alias mappings."""
    commands = upstream_map.get("commands", {})
    sourced = upstream_map.get("sourced", {})
    port_entries: dict[str, dict[str, Any]] = {}
    aliases: dict[str, dict[str, Any]] = {}
    untested: list[str] = []

    for command in sorted(ports):
        port = ports[command]
        call_info = commands.get(command)
        upstream_files = dict(sorted(call_info["files"].items())) if call_info else {}
        total_calls = int(call_info["total_calls"]) if call_info else 0
        sourced_in = list(sourced.get(command, []))
        has_test = bool(upstream_files or sourced_in)
        if not has_test:
            untested.append(command)
        port_entries[command] = {
            "command": command,
            "kind": port["kind"],
            "name": port["name"],
            "program": port["program"],
            "aliases": list(port["aliases"]),
            "candidates": list(port["candidates"]),
            "total_calls": total_calls,
            "files": upstream_files,
            "sourced_in": sourced_in,
            "has_upstream_test": has_test,
            "stub_compatible": not bool(sourced_in),
        }
        for alias in port["aliases"]:
            alias_calls = commands.get(alias)
            alias_files = dict(sorted(alias_calls["files"].items())) if alias_calls else {}
            alias_sourced = list(sourced.get(alias, []))
            aliases[alias] = {
                "alias_of": command,
                "program": port["program"],
                "total_calls": int(alias_calls["total_calls"]) if alias_calls else 0,
                "files": alias_files,
                "sourced_in": alias_sourced,
                "stub_compatible": not bool(alias_sourced),
            }

    enriched = dict(upstream_map)
    enriched["ports"] = port_entries
    enriched["aliases"] = dict(sorted(aliases.items()))
    enriched["untested_ports"] = untested
    return enriched


def render_text(result: dict[str, Any]) -> str:
    lines = [
        f"upstream tests: {result['test_root']}",
        f"files scanned: {result['files_scanned']}",
        f"commands called: {len(result['commands'])}",
    ]
    for name, info in result["commands"].items():
        lines.append(f"{name}  ({info['total_calls']} calls in {len(info['files'])} files)")
        for rel, count in info["files"].items():
            lines.append(f"    {rel}  x{count}")
    if result["sourced"]:
        lines.append("sourced (incompatible with a Bash stub):")
        for name, files in result["sourced"].items():
            lines.append(f"  {name}: {', '.join(files)}")
    ports = result.get("ports")
    if isinstance(ports, dict):
        lines.append(f"ported commands mapped: {len(ports)}")
        for name, info in ports.items():
            status = "tested" if info["has_upstream_test"] else "no_upstream_test"
            if info["sourced_in"]:
                status = "incompatible_sourced"
            lines.append(
                f"  {name}  [{info['kind']}]  {status}  ({info['total_calls']} calls)  -> {info['program']}"
            )
    aliases = result.get("aliases")
    if isinstance(aliases, dict) and aliases:
        lines.append("ported aliases:")
        for alias, info in aliases.items():
            lines.append(f"  {alias} -> {info['alias_of']}  ({info['total_calls']} calls)")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("test_root", type=Path, help="directory of upstream test files")
    parser.add_argument("--json", action="store_true", help="print JSON instead of text")
    parser.add_argument(
        "--with-ports",
        action="store_true",
        help="include mappings for ported rewrites and typed helpers",
    )
    parser.add_argument(
        "--rewrites-dir",
        type=Path,
        default=DEFAULT_REWRITES_DIR,
        help="directory holding Omarchy rewrite .program files",
    )
    parser.add_argument(
        "--helpers-dir",
        type=Path,
        default=DEFAULT_HELPERS_DIR,
        help="directory holding typed Omarchy helper modules",
    )
    parser.add_argument(
        "--prefer",
        choices=("rewrites", "helpers"),
        default="rewrites",
        help="active implementation when both a rewrite and helper cover a command",
    )
    args = parser.parse_args(argv)
    if not args.test_root.is_dir():
        print(f"not a directory: {args.test_root}", file=sys.stderr)
        return 2
    result = map_upstream(args.test_root)
    if args.with_ports:
        ports = discover_ports(
            rewrites_dir=args.rewrites_dir,
            helpers_dir=args.helpers_dir,
            prefer=args.prefer,
        )
        result = attach_ports(result, ports)
    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(render_text(result), end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
