#!/usr/bin/env python3
"""Fail if a tracked file is over the size limit or is an executable or archive.

Lists the files git tracks (read-only `git ls-files`) and flags any file that
is larger than MAX_BYTES, or whose first bytes match a native executable or an
archive format, unless its repository-relative path matches ALLOWED_PATTERNS.
Pass paths to check only those (for example the staged files in a hook).

Use `--baseline tools/large_files_baseline.json` to enforce a legacy ratchet:
existing tracked bloat is capped at its recorded byte size, any new or grown
file fails, and any removed or cleaned baseline entry fails until the baseline
is regenerated with `--write-baseline`. Use `--strict` to ignore the baseline
and require zero flagged files, or `--report-migration` to print the bloat
summary and externalization plan.
Python 3.9+.
"""
from __future__ import annotations

import argparse
import collections
import dataclasses
import fnmatch
import json
import re
import subprocess
import sys
from pathlib import Path

MAX_BYTES = 1024 * 1024
SCHEMA_VERSION = 1
DEFAULT_BASELINE = "tools/large_files_baseline.json"
MIB = 1024 * 1024

# Repository-relative glob patterns (fnmatch, forward slashes) that may hold a
# large or binary file. Keep this list short and say why each entry exists.
ALLOWED_PATTERNS = (
    # Bundled manifest index is text; the compressed body blob is binary by design.
    "src/bundled_manifests/bodies.bin",
    # Vendored upstream source is reviewed as third-party code, not project code.
    "vendor/*",
)

# Leading bytes of native executables and archive containers.
# Each entry is (offset, magic bytes, kind).
SIGNATURES = (
    (0, b"\x7fELF", "ELF executable"),
    (0, b"MZ", "Windows executable"),
    (0, b"\xfe\xed\xfa\xce", "Mach-O executable"),
    (0, b"\xfe\xed\xfa\xcf", "Mach-O executable"),
    (0, b"\xce\xfa\xed\xfe", "Mach-O executable"),
    (0, b"\xcf\xfa\xed\xfe", "Mach-O executable"),
    (0, b"\xca\xfe\xba\xbe", "Mach-O universal binary"),
    (0, b"\xca\xfe\xba\xbf", "Mach-O universal 64-bit binary"),
    (0, b"\xbe\xba\xfe\xca", "Mach-O universal binary"),
    (0, b"\x00asm", "WebAssembly module"),
    (0, b"PK\x03\x04", "zip archive"),
    (0, b"PK\x05\x06", "zip archive"),
    (0, b"PK\x07\x08", "zip archive"),
    (0, b"\x1f\x8b", "gzip archive"),
    (0, b"BZh", "bzip2 archive"),
    (0, b"\xfd7zXZ\x00", "xz archive"),
    (0, b"7z\xbc\xaf\x27\x1c", "7z archive"),
    (0, b"\x28\xb5\x2f\xfd", "zstd archive"),
    (0, b"Rar!\x1a\x07", "rar archive"),
    (257, b"ustar", "tar archive"),
)
SNIFF_BYTES = 512

_DATE_RE = re.compile(r"(20\d{2})[-_]?(0[1-9]|1[0-2])[-_]?(0[1-9]|[12]\d|3[01])")


@dataclasses.dataclass(frozen=True)
class Finding:
    path: str
    size: int
    kind: str | None
    problems: tuple[str, ...]
    reasons: tuple[str, ...]
    category: str
    migration_target: str


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def tracked_files(root: Path) -> list[str]:
    out = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z"],
        capture_output=True,
        check=True,
    ).stdout
    return [name for name in out.decode("utf-8", errors="replace").split("\0") if name]


def is_allowed(rel: str) -> bool:
    return any(fnmatch.fnmatchcase(rel, pattern) for pattern in ALLOWED_PATTERNS)


def binary_kind(head: bytes) -> str | None:
    for offset, magic, kind in SIGNATURES:
        if head[offset : offset + len(magic)] == magic:
            return kind
    return None


def category_for(kind: str | None) -> str:
    if kind is None:
        return "large-file"
    if "executable" in kind or "binary" in kind or "WebAssembly" in kind:
        return "executable"
    if "archive" in kind:
        return "archive"
    return "binary"


def migration_target_for(rel: str) -> str:
    if rel.startswith("benchmarks/"):
        match = _DATE_RE.search(rel)
        if match:
            return f"evidence-{''.join(match.groups())}"
        return "evidence-benchmarks"
    if rel == "bin/execute" or rel.startswith("bin/"):
        return "release-history"
    if rel.startswith("work/"):
        return "work-patch-preimages"
    return "external-assets"


def inspect_file(root: Path, rel: str) -> Finding | None:
    path = root / rel
    if path.is_symlink() or not path.is_file():
        return None
    size = path.stat().st_size
    problems: list[str] = []
    reasons: list[str] = []
    if size > MAX_BYTES:
        problems.append(f"{size} bytes is over the {MAX_BYTES} byte limit")
        reasons.append("over_max_bytes")
    with path.open("rb") as handle:
        kind = binary_kind(handle.read(SNIFF_BYTES))
    if kind is not None:
        problems.append(f"{kind} content")
        reasons.append(kind)
    if not problems:
        return None
    return Finding(
        path=rel,
        size=size,
        kind=kind,
        problems=tuple(problems),
        reasons=tuple(reasons),
        category=category_for(kind),
        migration_target=migration_target_for(rel),
    )


def problems_for(root: Path, rel: str) -> list[str]:
    finding = inspect_file(root, rel)
    return list(finding.problems) if finding is not None else []


def scan_candidates(root: Path, candidates: list[str]) -> list[Finding]:
    findings: list[Finding] = []
    seen: set[str] = set()
    for raw_rel in candidates:
        rel = raw_rel.replace("\\", "/")
        if rel in seen or is_allowed(rel):
            continue
        seen.add(rel)
        finding = inspect_file(root, rel)
        if finding is not None:
            findings.append(finding)
    findings.sort(key=lambda item: item.path)
    return findings


def build_baseline(findings: list[Finding]) -> dict:
    ordered = sorted(findings, key=lambda item: item.path)
    return {
        "schema_version": SCHEMA_VERSION,
        "max_bytes": MAX_BYTES,
        "total_files": len(ordered),
        "total_bytes": sum(item.size for item in ordered),
        "entries": [
            {
                "path": item.path,
                "bytes": item.size,
                "kind": item.kind,
                "reasons": list(item.reasons),
                "category": item.category,
                "migration_target": item.migration_target,
            }
            for item in ordered
        ],
    }


def write_baseline(path: Path, findings: list[Finding]) -> dict:
    data = build_baseline(findings)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8", newline="\n")
    return data


def load_baseline(path: Path) -> dict[str, dict]:
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("baseline JSON must be an object")
    entries = raw.get("entries")
    if not isinstance(entries, list):
        raise ValueError("baseline JSON must contain an 'entries' list")
    by_path: dict[str, dict] = {}
    for entry in entries:
        if not isinstance(entry, dict) or not isinstance(entry.get("path"), str):
            raise ValueError("each baseline entry must have a string 'path'")
        size = entry.get("bytes")
        if not isinstance(size, int) or isinstance(size, bool) or size < 0:
            raise ValueError(f"baseline entry {entry['path']!r} must have non-negative integer 'bytes'")
        rel = entry["path"].replace("\\", "/")
        if rel in by_path:
            raise ValueError(f"duplicate baseline entry {rel!r}")
        by_path[rel] = entry
    return by_path


def format_mib(num_bytes: int) -> str:
    return f"{num_bytes / MIB:.2f} MiB"


def format_migration_report(findings: list[Finding], top_n: int = 10) -> str:
    total_bytes = sum(item.size for item in findings)
    lines = [
        f"Tracked bloat migration plan: {len(findings)} file(s), {total_bytes:,} bytes ({format_mib(total_bytes)})",
    ]
    if not findings:
        lines.append("No flagged files remain; repository satisfies strict policy.")
        return "\n".join(lines)

    by_category: dict[str, list[int]] = collections.defaultdict(lambda: [0, 0])
    by_target: dict[str, list[int]] = collections.defaultdict(lambda: [0, 0])
    for item in findings:
        by_category[item.category][0] += 1
        by_category[item.category][1] += item.size
        by_target[item.migration_target][0] += 1
        by_target[item.migration_target][1] += item.size

    lines.append("")
    lines.append("By category:")
    for category, (count, size) in sorted(by_category.items(), key=lambda kv: (-kv[1][1], kv[0])):
        lines.append(f"  {category}: {count} file(s), {size:,} bytes ({format_mib(size)})")

    lines.append("")
    lines.append("By externalization target:")
    for target, (count, size) in sorted(by_target.items(), key=lambda kv: (-kv[1][1], kv[0])):
        lines.append(f"  {target}: {count} file(s), {size:,} bytes ({format_mib(size)})")

    lines.append("")
    lines.append("Largest files:")
    for item in sorted(findings, key=lambda item: (-item.size, item.path))[:top_n]:
        label = item.kind or "large file"
        lines.append(
            f"  {item.size:,} bytes ({format_mib(item.size)})  {item.path}  [{label}] -> {item.migration_target}"
        )

    lines.extend(
        [
            "",
            "Recommended externalization steps:",
            "  1. Upload each target bucket's raw binaries/archives to the matching GitHub Release tag (or external evidence repository).",
            "  2. Keep compact summaries and SHA-256 manifests in git in place of the raw files.",
            f"  3. Remove moved raw files from git and regenerate {DEFAULT_BASELINE} to ratchet down:",
            f"     python3 tools/check_large_files.py --baseline {DEFAULT_BASELINE} --write-baseline",
            "  4. Verify strict cleanliness once all buckets reach zero:",
            "     python3 tools/check_large_files.py --strict",
            "  5. Optional maintainer step (requires owner approval): rewrite history with git-filter-repo to shrink pack size.",
        ]
    )
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=repo_root())
    parser.add_argument(
        "--baseline",
        type=Path,
        default=None,
        help=f"JSON baseline file for legacy ratchet mode (e.g. {DEFAULT_BASELINE})",
    )
    parser.add_argument(
        "--write-baseline",
        action="store_true",
        help=f"write/update the baseline JSON from current flagged files (defaults to <root>/{DEFAULT_BASELINE})",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="ignore any baseline and fail on every flagged file",
    )
    parser.add_argument(
        "--report-migration",
        action="store_true",
        help="print total bloat bytes, target buckets, and externalization migration steps",
    )
    parser.add_argument(
        "paths",
        nargs="*",
        help="repository-relative paths to check instead of every tracked file",
    )
    args = parser.parse_args(argv)

    if args.write_baseline and args.paths:
        print("error: --write-baseline cannot be combined with explicit paths", file=sys.stderr)
        return 2
    if args.write_baseline and args.strict:
        print("error: --write-baseline cannot be combined with --strict", file=sys.stderr)
        return 2

    root = args.root.resolve()
    try:
        candidates = args.paths or tracked_files(root)
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"error: could not list tracked files in {root}: {error}", file=sys.stderr)
        return 2

    findings = scan_candidates(root, candidates)

    if args.write_baseline:
        baseline_path = args.baseline if args.baseline is not None else root / DEFAULT_BASELINE
        data = write_baseline(baseline_path, findings)
        total_bytes = data["total_bytes"]
        print(
            f"wrote baseline {baseline_path}: {data['total_files']} file(s), "
            f"{total_bytes:,} bytes ({format_mib(total_bytes)})"
        )
        if args.report_migration:
            print("")
            print(format_migration_report(findings))
        return 0

    if args.report_migration:
        print(format_migration_report(findings))
        if args.baseline is None and not args.strict:
            return 0
        print("")

    if args.baseline is not None and not args.strict:
        try:
            baseline_entries = load_baseline(args.baseline)
        except (OSError, ValueError, json.JSONDecodeError) as error:
            print(f"error: could not load baseline {args.baseline}: {error}", file=sys.stderr)
            return 2

        current_by_path = {item.path: item for item in findings}
        scoped_paths = {p.replace("\\", "/") for p in args.paths} if args.paths else None

        new_findings: list[Finding] = []
        grown_findings: list[tuple[Finding, int]] = []
        legacy_bytes = 0
        legacy_count = 0

        for item in findings:
            entry = baseline_entries.get(item.path)
            if entry is None:
                new_findings.append(item)
            elif item.size > entry["bytes"]:
                grown_findings.append((item, entry["bytes"]))
            else:
                legacy_count += 1
                legacy_bytes += item.size

        resolved_entries: list[tuple[str, int]] = []
        for rel, entry in sorted(baseline_entries.items()):
            if scoped_paths is not None and rel not in scoped_paths:
                continue
            if rel not in current_by_path:
                resolved_entries.append((rel, entry["bytes"]))

        for item in new_findings:
            print(f"NEW: {item.path}: {'; '.join(item.problems)}")
        for item, old_size in grown_findings:
            delta = item.size - old_size
            print(
                f"GROWN: {item.path}: {item.size} bytes exceeds baselined {old_size} bytes (+{delta} bytes)"
            )
        for rel, old_size in resolved_entries:
            print(
                f"RESOLVED: {rel} (was {old_size} bytes); "
                f"update baseline with --baseline {args.baseline} --write-baseline to ratchet down"
            )

        if new_findings or grown_findings or resolved_entries:
            print(
                f"baseline check failed: {len(new_findings)} new, {len(grown_findings)} grown, "
                f"{len(resolved_entries)} resolved "
                f"({legacy_count} legacy file(s), {legacy_bytes:,} bytes ({format_mib(legacy_bytes)}) tracked)"
            )
            return 1

        print(
            f"checked {len(candidates)} file(s): baseline satisfied "
            f"({legacy_count} legacy file(s), {legacy_bytes:,} bytes ({format_mib(legacy_bytes)}) tracked)"
        )
        return 0

    for item in findings:
        print(f"{item.path}: {'; '.join(item.problems)}")

    if findings:
        total_bytes = sum(item.size for item in findings)
        print(
            f"{len(findings)} file(s) flagged ({total_bytes:,} bytes, {format_mib(total_bytes)}); "
            "move raw evidence out of git or add a reviewed allow-list entry"
        )
        return 1
    print(f"checked {len(candidates)} file(s): none flagged")
    return 0


if __name__ == "__main__":
    sys.exit(main())
