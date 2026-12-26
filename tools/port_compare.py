#!/usr/bin/env python3
"""Compare Omarchy Bash originals with their Execute ports, case by case.

Each port lives in examples/omarchy-ports/<script>/ with:

  original.sh   the Bash script as upstream wrote it, with a copyright header
  port.program  the Execute port
  case.json     the cases: argv, inputs, environment, files, stdin, and fake binaries

For every case the harness runs the Bash original and the port in two fresh sandbox
directories. Both get the same argv and environment, the same initial files, and a
PATH whose first entry holds fake versions of the external commands the case names.
Each fake appends its name and argv to a shared log and prints its configured output.
The harness then compares exit status, stdout, stderr, the fake-call log, and the
final file tree of each run, byte for byte.

Unix only. The fakes are POSIX shell scripts, so this runs in CI on Linux, not on
Windows. Standard library only.

Usage:
  python3 tools/port_compare.py                 all ports under examples/omarchy-ports
  python3 tools/port_compare.py --only NAME     one port directory
  python3 tools/port_compare.py --binary PATH   the execute binary to test
  python3 tools/port_compare.py --check-inventory --inventory docs/omarchy-inventory.json --upstream-bin DIR [--json] [--write-inventory OUT]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
PORTS_DIR = ROOT / "examples" / "omarchy-ports"
DEFAULT_INVENTORY = ROOT / "docs" / "omarchy-inventory.json"
MANIFESTS = ROOT / "manifests"
RUN_TIMEOUT = 30
OMARCHY_REPOSITORY = "https://github.com/omacom/omarchy"
BINARY_SNIFF_BYTES = 8192
BINARY_MAGICS = (b"\x7fELF", b"\xfe\xed\xfa", b"\xca\xfe\xba\xbe", b"\xcf\xfa\xed\xfe", b"MZ")

# Fake every run has, so a port's bookkeeping can always be checked.
FAKE_PROLOGUE = """#!/bin/sh
name=$(basename "$0")
{
  printf '%s' "$name"
  for argument in "$@"; do
    printf ' [%s]' "$argument"
  done
  printf '\\n'
} >> "$PORT_FAKE_LOG"
"""


def fake_script(name: str, spec: dict[str, Any]) -> str:
    """A shell script that logs its call, then runs the case's body or prints its output."""
    lines = [FAKE_PROLOGUE]
    if "stdout" in spec:
        lines.append(f"printf '%s' {shell_quote(spec['stdout'])}\n")
    if "body" in spec:
        # The body's last command sets the fake's status, unless the case fixes one.
        lines.append(spec["body"] + "\n")
        if "status" in spec:
            lines.append(f"exit {int(spec['status'])}\n")
    else:
        lines.append(f"exit {int(spec.get('status', 0))}\n")
    return "".join(lines)


def shell_quote(text: str) -> str:
    return "'" + text.replace("'", "'\\''") + "'"


def tree_digest(root: Path) -> dict[str, str]:
    """Relative path to a digest of each file, directory, or symlink under root."""
    found: dict[str, str] = {}
    if not root.exists():
        return found
    for current, directories, files in os.walk(root):
        for name in sorted(directories + files):
            path = Path(current) / name
            relative = path.relative_to(root).as_posix()
            if path.is_symlink():
                found[relative] = "symlink:" + os.readlink(path)
            elif path.is_dir():
                found[relative] = "dir"
            else:
                digest = hashlib.sha256(path.read_bytes()).hexdigest()
                found[relative] = f"file:{digest}"
    return found


class Sandbox:
    """One fresh directory tree for one run."""

    def __init__(self, case: dict[str, Any]):
        self.path = Path(tempfile.mkdtemp(prefix="port-compare-"))
        self.home = self.path / "home"
        self.work = self.path / "work"
        self.bin = self.path / "bin"
        self.log = self.path / "fake.log"
        for directory in (self.home, self.work, self.bin):
            directory.mkdir()
        self.log.write_text("")
        for name, spec in case.get("fakes", {}).items():
            script = self.bin / name
            script.write_text(fake_script(name, spec))
            script.chmod(script.stat().st_mode | stat.S_IEXEC | stat.S_IXGRP | stat.S_IXOTH)
        for relative, content in case.get("files", {}).items():
            root_name, _, inner = relative.partition("/")
            root = {"home": self.home, "work": self.work}.get(root_name, self.work)
            target = root / (inner if root_name in ("home", "work") else relative)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content)

    def environment(self, case: dict[str, Any]) -> dict[str, str]:
        env = {
            "PATH": f"{self.bin}:/usr/bin:/bin",
            "HOME": str(self.home),
            "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8",
            "PORT_FAKE_LOG": str(self.log),
        }
        env.update(case.get("env", {}))
        return env

    def snapshot(self) -> dict[str, Any]:
        return {
            "fake_calls": self.log.read_text(),
            "home": tree_digest(self.home),
            "work": tree_digest(self.work),
        }

    def remove(self) -> None:
        shutil.rmtree(self.path, ignore_errors=True)


def run_once(command: list[str], sandbox: Sandbox, case: dict[str, Any]) -> dict[str, Any]:
    stdin = case.get("stdin", "").encode()
    try:
        completed = subprocess.run(
            command,
            cwd=sandbox.work,
            env=sandbox.environment(case),
            input=stdin,
            capture_output=True,
            timeout=RUN_TIMEOUT,
        )
        status = completed.returncode
        stdout, stderr = completed.stdout, completed.stderr
    except subprocess.TimeoutExpired as error:
        status, stdout, stderr = -1, error.stdout or b"", (error.stderr or b"") + b"<timeout>"
    result = {"status": status, "stdout": stdout.decode(errors="replace"), "stderr": stderr.decode(errors="replace")}
    result.update(sandbox.snapshot())
    # Each run has its own temporary root, so paths under it differ between the two runs.
    root = str(sandbox.path)
    for key in ("stdout", "stderr", "fake_calls"):
        result[key] = result[key].replace(root, "<SANDBOX>")
    return result


def run_case(port: Path, case: dict[str, Any], binary: Path) -> list[str]:
    argv = case.get("argv", [])
    inputs = case.get("inputs", {})
    original = [ "bash", str(port / "original.sh"), *argv]
    program = str(port / "port.program")
    execute = [str(binary), "run", program, "--manifest-dir", str(MANIFESTS)]
    for name, value in inputs.items():
        execute += ["--input", f"{name}={value}"]
    execute += ["--", *argv]

    sandboxes = [Sandbox(case), Sandbox(case)]
    try:
        bash_result = run_once(original, sandboxes[0], case)
        port_result = run_once(execute, sandboxes[1], case)
    finally:
        for sandbox in sandboxes:
            sandbox.remove()
    return differences(bash_result, port_result)


def differences(expected: dict[str, Any], actual: dict[str, Any]) -> list[str]:
    problems = []
    for key in ("status", "stdout", "stderr", "fake_calls", "home", "work"):
        if expected[key] != actual[key]:
            problems.append(f"{key}: bash={expected[key]!r} port={actual[key]!r}")
    return problems


def load_cases(port: Path) -> list[dict[str, Any]]:
    data = json.loads((port / "case.json").read_text())
    if data.get("version") != 1:
        raise SystemExit(f"{port}: case.json version must be 1")
    return data["cases"]


def check_port(port: Path) -> None:
    for name in ("original.sh", "port.program", "case.json"):
        if not (port / name).is_file():
            raise SystemExit(f"{port}: missing {name}")
    header = (port / "original.sh").read_text().splitlines()[:8]
    if not any("MIT License" in line for line in header):
        raise SystemExit(f"{port}: original.sh needs its MIT license header")


def normalize_lf(data: bytes) -> bytes:
    """Normalize CRLF line endings to LF so hashes agree across platforms."""
    return data.replace(b"\r\n", b"\n")


def is_binary_bytes(data: bytes) -> bool:
    """Heuristic check for native binaries or files containing NUL bytes."""
    sample = data[:BINARY_SNIFF_BYTES]
    return any(sample.startswith(magic) for magic in BINARY_MAGICS) or b"\x00" in sample


def classify_content(data: bytes) -> tuple[str, str]:
    """Return (kind, shebang) where kind is bash, sh, python, binary, or other."""
    if is_binary_bytes(data):
        return "binary", ""
    normalized = normalize_lf(data)
    if not normalized.startswith(b"#!"):
        return "other", ""
    first_line = normalized.split(b"\n", 1)[0].decode("utf-8", errors="replace").strip()
    tokens = first_line[2:].strip().split()
    if not tokens:
        return "other", first_line
    interpreter = os.path.basename(tokens[0])
    if interpreter == "env":
        # Skip env options such as `-S` or `VAR=value` assignments.
        target = ""
        for token in tokens[1:]:
            if token == "-S":
                continue
            if token.startswith("-") or "=" in token:
                continue
            target = os.path.basename(token)
            break
        interpreter = target
    if interpreter == "bash":
        return "bash", first_line
    if interpreter in ("sh", "dash", "ash"):
        return "sh", first_line
    if interpreter.startswith("python"):
        return "python", first_line
    return "other", first_line


def strip_mit_header(data: bytes) -> bytes:
    """Normalize CRLF to LF and strip the copied-from-Omarchy MIT comment header."""
    text = normalize_lf(data)
    lines = text.splitlines(keepends=True)
    if not lines or not lines[0].startswith(b"#!"):
        return text
    index = 1
    while index < len(lines) and lines[index].startswith(b"#"):
        index += 1
    if index > 1 and any(b"MIT License" in line for line in lines[1:index]):
        return lines[0] + b"".join(lines[index:])
    return text


def scan_omarchy_bin(
    bin_dir: Path | str,
    *,
    release_tag: str = "",
    commit: str = "",
    repository: str = OMARCHY_REPOSITORY,
) -> dict[str, Any]:
    """Deterministically inventory executable/script entries in an Omarchy bin/ directory.

    Follows symlinks that resolve to regular files (installed packages often expose
    /usr/share/omarchy/bin/* as symlinks to /usr/bin/*), skips directories and
    broken symlinks, classifies entries as bash/sh/python/binary/other, and hashes
    LF-normalized bytes for text files (raw bytes for binaries).
    """
    directory = Path(bin_dir)
    if not directory.is_dir():
        raise ValueError(f"upstream bin directory does not exist: {directory}")

    commands: list[dict[str, Any]] = []
    interpreters: dict[str, int] = {}
    kinds: dict[str, int] = {}

    for entry in sorted(directory.iterdir(), key=lambda p: p.name):
        if not entry.is_file():
            continue
        raw = entry.read_bytes()
        kind, shebang = classify_content(raw)
        if kind == "binary":
            payload = raw
            line_count = 0
        else:
            payload = normalize_lf(raw)
            line_count = len(payload.splitlines())
        digest = hashlib.sha256(payload).hexdigest()
        commands.append(
            {
                "path": f"bin/{entry.name}",
                "sha256": digest,
                "bytes": len(payload),
                "lines": line_count,
                "shebang": shebang,
                "kind": kind,
            }
        )
        kinds[kind] = kinds.get(kind, 0) + 1
        if shebang:
            interpreters[shebang] = interpreters.get(shebang, 0) + 1

    return {
        "version": 1,
        "repository": repository,
        "release_tag": release_tag,
        "commit": commit,
        "scope": (
            "Direct files in bin/ only; sourced shell configuration, installers, "
            "migrations, QML and package integration require separate inventories."
        ),
        "method": (
            "Deterministic read-only inventory with LF-normalized SHA-256 digests "
            "for text files and raw SHA-256 digests for binaries. No upstream code "
            "was executed."
        ),
        "command_count": len(commands),
        "interpreters": dict(sorted(interpreters.items())),
        "kinds": dict(sorted(kinds.items())),
        "commands": commands,
    }


def _inventory_index(inventory: dict[str, Any]) -> dict[str, dict[str, Any]]:
    """Map canonical 'bin/<name>' path to its inventory entry."""
    indexed: dict[str, dict[str, Any]] = {}
    for entry in inventory.get("commands", []):
        raw_path = entry["path"].replace("\\", "/")
        name = raw_path.rsplit("/", 1)[-1]
        indexed[f"bin/{name}"] = entry
    return indexed


def discover_ports(ports_dir: Path | str) -> dict[str, dict[str, Any]]:
    """Discover ported Omarchy commands under examples/omarchy-ports/."""
    root = Path(ports_dir)
    if not root.is_dir():
        return {}
    found: dict[str, dict[str, Any]] = {}
    for entry in sorted(root.iterdir(), key=lambda p: p.name):
        if entry.is_dir():
            original = entry / "original.sh"
            has_port = (
                original.is_file()
                or (entry / "port.program").is_file()
                or (entry / "case.json").is_file()
                or (entry / f"{entry.name}.program").is_file()
            )
            if has_port:
                found[entry.name] = {
                    "port_path": entry.name,
                    "original": original if original.is_file() else None,
                }
        elif entry.is_file() and entry.suffix == ".program":
            found.setdefault(
                entry.stem,
                {
                    "port_path": entry.name,
                    "original": None,
                },
            )
    return found


def diff_inventory(
    pinned_inventory: dict[str, Any],
    live_inventory: dict[str, Any],
    ports_dir: Path | str | None = PORTS_DIR,
) -> dict[str, Any]:
    """Compare a pinned inventory against a live inventory and flag affected ports.

    drift_ratio is (added + removed + changed) / len(pinned | live), or 0.0 when
    both inventories are empty.
    """
    pinned_map = _inventory_index(pinned_inventory)
    live_map = _inventory_index(live_inventory)

    pinned_keys = set(pinned_map)
    live_keys = set(live_map)

    added = sorted(live_keys - pinned_keys)
    removed = sorted(pinned_keys - live_keys)
    changed: list[str] = []
    unchanged: list[str] = []
    for path in sorted(pinned_keys & live_keys):
        if pinned_map[path].get("sha256") == live_map[path].get("sha256"):
            unchanged.append(path)
        else:
            changed.append(path)

    union_size = len(pinned_keys | live_keys)
    drift_count = len(added) + len(removed) + len(changed)
    drift_ratio = (drift_count / union_size) if union_size else 0.0

    removed_set = set(removed)
    changed_set = set(changed)
    affected_ports: list[dict[str, Any]] = []
    if ports_dir is not None:
        for command, info in sorted(discover_ports(ports_dir).items()):
            cmd_path = f"bin/{command}"
            if cmd_path in removed_set:
                reason = "removed"
            elif cmd_path in changed_set:
                reason = "changed"
            else:
                continue
            original_path: Path | None = info["original"]
            original_matches_live: bool | None = None
            if original_path is not None:
                live_entry = live_map.get(cmd_path)
                if live_entry is not None:
                    stripped = strip_mit_header(original_path.read_bytes())
                    orig_hash = hashlib.sha256(stripped).hexdigest()
                    original_matches_live = orig_hash == live_entry.get("sha256")
                else:
                    original_matches_live = False
            affected_ports.append(
                {
                    "command": command,
                    "path": cmd_path,
                    "reason": reason,
                    "status": "stale",
                    "port_path": info["port_path"],
                    "has_original": original_path is not None,
                    "original_matches_live": original_matches_live,
                }
            )

    return {
        "pinned_release_tag": pinned_inventory.get("release_tag", ""),
        "pinned_commit": pinned_inventory.get("commit", ""),
        "live_release_tag": live_inventory.get("release_tag", ""),
        "live_commit": live_inventory.get("commit", ""),
        "pinned_count": len(pinned_map),
        "live_count": len(live_map),
        "added": added,
        "removed": removed,
        "changed": changed,
        "unchanged": unchanged,
        "drift_ratio": round(drift_ratio, 6),
        "affected_ports": affected_ports,
    }


def render_inventory_json(inventory: dict[str, Any]) -> str:
    """Serialize an inventory dict to deterministic LF-terminated JSON."""
    return json.dumps(inventory, indent=2) + "\n"


def format_inventory_diff(diff: dict[str, Any]) -> str:
    """Render a concise human-readable inventory drift report."""
    pinned_label = diff["pinned_release_tag"] or diff["pinned_commit"][:12] or "pinned"
    live_label = diff["live_release_tag"] or diff["live_commit"][:12] or "live"
    lines = [
        f"inventory drift: {pinned_label} ({diff['pinned_count']} commands) -> "
        f"{live_label} ({diff['live_count']} commands)",
        f"  added:       {len(diff['added'])}",
        f"  removed:     {len(diff['removed'])}",
        f"  changed:     {len(diff['changed'])}",
        f"  unchanged:   {len(diff['unchanged'])}",
        f"  drift_ratio: {diff['drift_ratio']:.6f}",
        f"  affected_ports: {len(diff['affected_ports'])}",
    ]
    for port in diff["affected_ports"]:
        detail = port["reason"]
        if port["original_matches_live"] is True:
            detail += ", original.sh matches live"
        elif port["original_matches_live"] is False:
            detail += ", original.sh differs from live"
        lines.append(f"    stale  {port['command']} ({detail})")
    return "\n".join(lines)


def check_port_freshness(port: Path, upstream_bin: Path) -> str | None:
    """Return a staleness reason if port/original.sh differs from upstream_bin."""
    upstream = upstream_bin / port.name
    if not upstream.is_file():
        return f"upstream command removed: {upstream}"
    raw_upstream = upstream.read_bytes()
    if is_binary_bytes(raw_upstream):
        upstream_hash = hashlib.sha256(raw_upstream).hexdigest()
    else:
        upstream_hash = hashlib.sha256(normalize_lf(raw_upstream)).hexdigest()
    orig_hash = hashlib.sha256(strip_mit_header((port / "original.sh").read_bytes())).hexdigest()
    if orig_hash != upstream_hash:
        return f"upstream hash changed: original={orig_hash[:12]} live={upstream_hash[:12]}"
    return None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--ports", type=Path, default=PORTS_DIR)
    parser.add_argument("--only", help="one port directory name")
    parser.add_argument("--binary", type=Path, default=None)
    parser.add_argument("--check-inventory", action="store_true", help="diff --inventory against --upstream-bin")
    parser.add_argument("--inventory", type=Path, default=DEFAULT_INVENTORY, help="pinned omarchy-inventory.json path")
    parser.add_argument("--upstream-bin", type=Path, default=None, help="path to upstream/installed omarchy bin/ directory")
    parser.add_argument("--json", action="store_true", help="emit JSON output for --check-inventory")
    parser.add_argument("--write-inventory", type=Path, default=None, help="write scanned live inventory JSON to OUT")
    parser.add_argument("--release-tag", default="", help="optional release tag recorded by --write-inventory")
    parser.add_argument("--commit", default="", help="optional commit SHA recorded by --write-inventory")
    args = parser.parse_args(argv)
    # Runs happen in sandboxes with their own working directory, so paths must be absolute.
    args.ports = args.ports.resolve()

    if args.check_inventory:
        if args.upstream_bin is None:
            raise SystemExit("--check-inventory requires --upstream-bin DIR")
        if not args.upstream_bin.is_dir():
            raise SystemExit(f"upstream bin directory does not exist: {args.upstream_bin}")
        if not args.inventory.is_file():
            raise SystemExit(f"inventory file does not exist: {args.inventory}")
        pinned = json.loads(args.inventory.read_text(encoding="utf-8"))
        live = scan_omarchy_bin(args.upstream_bin, release_tag=args.release_tag, commit=args.commit)
        diff = diff_inventory(pinned, live, ports_dir=args.ports)
        if args.write_inventory is not None:
            args.write_inventory.parent.mkdir(parents=True, exist_ok=True)
            with open(args.write_inventory, "w", encoding="utf-8", newline="\n") as handle:
                handle.write(render_inventory_json(live))
        if args.json:
            sys.stdout.write(json.dumps(diff, indent=2) + "\n")
        else:
            print(format_inventory_diff(diff))
        if args.write_inventory is not None:
            return 0
        has_drift = bool(diff["added"] or diff["removed"] or diff["changed"])
        return 1 if has_drift else 0

    if os.name != "posix":
        raise SystemExit("port_compare runs the Bash originals and POSIX fakes; use a Unix host")
    binary = args.binary or next(
        (path for path in (ROOT / "target" / "release" / "execute", ROOT / "target" / "debug" / "execute") if path.is_file()),
        None,
    )
    if binary is None or not binary.is_file():
        raise SystemExit("build the execute binary first: cargo build --release --bin execute")
    binary = binary.resolve()

    ports = sorted(path for path in args.ports.iterdir() if path.is_dir() and (path / "case.json").is_file())
    if args.only:
        ports = [port for port in ports if port.name == args.only]
        if not ports:
            raise SystemExit(f"no port named {args.only!r}")
    failures = 0
    stale = 0
    total = 0
    for port in ports:
        check_port(port)
        if args.upstream_bin is not None:
            reason = check_port_freshness(port, args.upstream_bin)
            if reason is not None:
                stale += 1
                print(f"STALE {port.name}: {reason}")
        for case in load_cases(port):
            total += 1
            problems = run_case(port, case, binary)
            label = f"{port.name} :: {case['name']}"
            if problems:
                failures += 1
                print(f"FAIL {label}")
                for problem in problems:
                    print(f"     {problem}")
            else:
                print(f"ok   {label}")
    print(f"{total - failures}/{total} cases identical across {len(ports)} port(s)")
    if stale:
        print(f"{stale} stale port(s) against {args.upstream_bin}")
    return 1 if (failures or stale) else 0


if __name__ == "__main__":
    sys.exit(main())
