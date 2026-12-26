#!/usr/bin/env python3
"""Check that every `unsafe` block and `unsafe impl` has a `// SAFETY:` comment.

This is a platform-independent companion to clippy's `undocumented_unsafe_blocks`:
clippy only sees the cfg of the target it compiles, while this scan reads every Rust
file, so Unix-only and Windows-only code are checked from either host.

A block passes when the comment block directly above its line (blank lines not
allowed in between) contains `SAFETY:`, or when the same line does. `unsafe fn`
declarations are documented with a `# Safety` section and are not gated here, though
`--summary` and `--audit-json` inventory them alongside blocks and impls.

Usage:
  python3 tools/check_unsafe.py              check the tree; exit 1 on a finding
  python3 tools/check_unsafe.py --list       list every unsafe block with its status
  python3 tools/check_unsafe.py --summary    summarize unsafe blocks, fns, and impls
  python3 tools/check_unsafe.py --audit-json emit a JSON inventory grouped by file/category
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCAN_DIRS = ("src", "tests", "browser", "fuzz", "examples", "benches")
UNSAFE_BLOCK = re.compile(r"(?<![\w\"'])unsafe\s*\{")
UNSAFE_IMPL = re.compile(r"(?<![\w\"'])unsafe\s+impl\b")
UNSAFE_FN = re.compile(r"(?<![\w\"'])unsafe\s+fn\b")

CATEGORY_POSIX = "POSIX FFI"
CATEGORY_WIN32 = "Win32 FFI"
CATEGORY_MACOS = "macOS FFI"
CATEGORY_TEST = "test-only"
CATEGORIES = (CATEGORY_POSIX, CATEGORY_WIN32, CATEGORY_MACOS, CATEGORY_TEST)

WIN32_SYMBOL_RE = re.compile(
    r"\b(?:"
    r"windows_sys|CreateFileW|CreateNamedPipeW|GetAce|EqualSid|CopySid|"
    r"GetSecurityDescriptorControl|GetSecurityDescriptorDacl|GetSecurityDescriptorOwner|"
    r"ConvertStringSecurityDescriptorToSecurityDescriptorW|SetNamedSecurityInfoW|"
    r"GetNamedSecurityInfoW|LocalFree|OVERLAPPED|ACCESS_ALLOWED_ACE|"
    r"GetFileInformationByHandleEx|GetFileInformationByHandle|SetFileInformationByHandle|"
    r"MoveFileExW|FlushFileBuffers|CreateJobObjectW|SetInformationJobObject|"
    r"AssignProcessToJobObject|GetStdHandle|SetHandleInformation|OpenProcess|"
    r"TerminateProcess|WaitForSingleObject|GetConsoleMode|SetConsoleMode|"
    r"CloseHandle|DuplicateHandle|DeviceIoControl|CancelIoEx|GetOverlappedResult|"
    r"CreateEventW|SetEvent|SetEntriesInAclW|ReadFile|WriteFile"
    r")\b"
)
MACOS_SYMBOL_RE = re.compile(
    r"\b(?:"
    r"proc_pidinfo|F_FULLFSYNC|PROC_PIDLISTFDS|kqueue|kevent|EVFILT_PROC|NOTE_EXIT|"
    r"mach_[a-zA-Z0-9_]*|libproc"
    r")\b"
)
CFG_ATTR_RE = re.compile(r"#\[\s*(cfg\s*\(.*\)|test(?:\s*\([^)]*\))?)\s*\]")
TEST_CFG_RE = re.compile(r"^test\b|\bcfg\s*\([^)]*\btest\b")
NOT_CLAUSE_RE = re.compile(r"\bnot\s*\((?:[^()]*|\([^()]*\))*\)")
MULTI_ATTR_LINE_RE = re.compile(r"^\s*#\[")
BLOCK_OR_ITEM_START_RE = re.compile(r"\b(?:mod|fn|impl|struct|enum|trait|const|static|let)\b")


def strip_strings(line: str) -> str:
    """Blank out string and char literals so `unsafe {` inside text is not matched."""
    out = []
    quote = None
    i = 0
    while i < len(line):
        ch = line[i]
        if quote:
            if ch == "\\":
                out.append("  ")
                i += 2
                continue
            if ch == quote:
                quote = None
            out.append(" ")
        elif ch in "\"'":
            # A lifetime (`'a`) is not a char literal; keep it.
            if ch == "'" and i + 2 < len(line) and line[i + 2] != "'" and line[i + 1].isalpha():
                out.append(ch)
            else:
                quote = ch
                out.append(" ")
        elif line.startswith("//", i):
            break
        else:
            out.append(ch)
        i += 1
    return "".join(out)


def documented(lines: list[str], index: int) -> bool:
    """True when the comment block above line `index` has a SAFETY: marker."""
    if "SAFETY:" in lines[index]:
        return True
    found = False
    i = index - 1
    while i >= 0:
        stripped = lines[i].strip()
        if not stripped.startswith("//"):
            break
        if "SAFETY:" in stripped:
            found = True
        i -= 1
    return found


def fn_documented(lines: list[str], index: int) -> bool:
    """True when an `unsafe fn` has a `# Safety` or `SAFETY:` comment above it."""
    if "SAFETY:" in lines[index] or "# Safety" in lines[index]:
        return True
    found = False
    i = index - 1
    while i >= 0:
        stripped = lines[i].strip()
        if not stripped:
            i -= 1
            continue
        if stripped.startswith("#["):
            i -= 1
            continue
        if not stripped.startswith("//"):
            break
        if re.search(r"#\s*safety\b|SAFETY:", stripped, re.IGNORECASE):
            found = True
        i -= 1
    return found


def _strip_not_clauses(cfg_expr: str) -> str:
    """Remove `not(...)` clauses so `not(windows)` is not mistaken for Windows code."""
    prev = None
    cur = cfg_expr
    while cur != prev:
        prev = cur
        cur = NOT_CLAUSE_RE.sub("", cur)
    return cur


def _classify_cfg_list(cfgs: list[str]) -> tuple[bool, bool, bool]:
    """Return `(is_test, is_win32, is_macos)` from enclosing cfg/test attributes."""
    is_test = False
    is_win32 = False
    is_macos = False
    for raw_cfg in cfgs:
        if TEST_CFG_RE.search(raw_cfg):
            is_test = True
        positive = _strip_not_clauses(raw_cfg)
        if re.search(r'\bwindows\b|target_os\s*=\s*"windows"', positive):
            is_win32 = True
        if re.search(r'target_os\s*=\s*"macos"', positive) and not re.search(
            r'target_os\s*=\s*"linux"', positive
        ):
            is_macos = True
    return is_test, is_win32, is_macos


def _extract_attr_text(raw: str) -> list[str]:
    attrs = []
    for match in CFG_ATTR_RE.finditer(raw):
        attrs.append(match.group(1).strip())
    return attrs


def _enclosing_cfgs_by_line(lines: list[str]) -> list[list[str]]:
    """Track enclosing `#[cfg(...)]` and `#[test]` attributes per line using brace depth."""
    result: list[list[str]] = []
    stack: list[tuple[int, list[str]]] = []
    pending: list[str] = []
    depth = 0
    in_cfg_multiline = False
    cfg_buf: list[str] = []
    cfg_paren_depth = 0

    for raw in lines:
        code = strip_strings(raw)
        stripped = raw.strip()

        if in_cfg_multiline:
            cfg_buf.append(stripped)
            cfg_paren_depth += stripped.count("(") - stripped.count(")")
            if cfg_paren_depth <= 0 and "]" in stripped:
                joined = " ".join(cfg_buf)
                pending.extend(_extract_attr_text(joined))
                in_cfg_multiline = False
                cfg_buf = []
                cfg_paren_depth = 0
        elif MULTI_ATTR_LINE_RE.match(stripped):
            extracted = _extract_attr_text(stripped)
            if extracted:
                pending.extend(extracted)
            elif re.match(r"^\s*#\[\s*cfg\s*\(", stripped) and "]" not in stripped:
                in_cfg_multiline = True
                cfg_buf = [stripped]
                cfg_paren_depth = stripped.count("(") - stripped.count(")")

        active_cfgs: list[str] = []
        for _, entry_cfgs in stack:
            active_cfgs.extend(entry_cfgs)
        active_cfgs.extend(pending)
        result.append(active_cfgs)

        # Advance brace depth on code outside strings and comments.
        for ch in code:
            if ch == "{":
                depth += 1
                if pending:
                    stack.append((depth, pending))
                    pending = []
            elif ch == "}":
                while stack and stack[-1][0] >= depth:
                    stack.pop()
                if depth > 0:
                    depth -= 1
            elif ch == ";" and pending and not BLOCK_OR_ITEM_START_RE.search(code):
                pending = []
            elif ch == ";" and pending and "use " in code:
                pending = []

        # Clear dangling pending cfg after a single-line statement ending in `;`.
        if code.rstrip().endswith(";") and "{" not in code and pending:
            pending = []

    return result


def _local_snippet(lines: list[str], index: int) -> str:
    """Return text for the unsafe statement/block around `index` without crossing items."""
    raw = lines[index]
    parts = [raw]
    code = strip_strings(raw)
    open_braces = code.count("{") - code.count("}")
    if open_braces > 0:
        depth = open_braces
        j = index + 1
        while j < len(lines) and depth > 0 and j < index + 30:
            next_line = lines[j]
            parts.append(next_line)
            next_code = strip_strings(next_line)
            depth += next_code.count("{") - next_code.count("}")
            j += 1
    else:
        # Single-line block or impl: include continuation lines only until `;` or `}` if open.
        if ";" not in code and "}" not in code and index + 1 < len(lines):
            parts.append(lines[index + 1])
    return "\n".join(parts)


def classify_entry(relative: str, lines: list[str], index: int, enclosing_cfgs: list[str]) -> str:
    """Classify an unsafe site into POSIX FFI, Win32 FFI, macOS FFI, or test-only."""
    if relative.startswith(("tests/", "benches/")) or relative.endswith("_tests.rs"):
        return CATEGORY_TEST

    cfg_test, cfg_win32, cfg_macos = _classify_cfg_list(enclosing_cfgs)
    if cfg_test:
        return CATEGORY_TEST

    lower_rel = relative.lower()
    snippet = _local_snippet(lines, index)

    if "windows" in lower_rel or cfg_win32 or WIN32_SYMBOL_RE.search(snippet):
        return CATEGORY_WIN32

    if cfg_macos or MACOS_SYMBOL_RE.search(snippet):
        return CATEGORY_MACOS

    return CATEGORY_POSIX


def scan(path: Path) -> list[tuple[int, str, bool]]:
    """Scan a Rust file for `unsafe` blocks and `unsafe impl` declarations."""
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    results = []
    for number, raw in enumerate(lines):
        code = strip_strings(raw)
        if UNSAFE_BLOCK.search(code) or UNSAFE_IMPL.search(code):
            kind = "impl" if UNSAFE_IMPL.search(code) else "block"
            results.append((number + 1, kind, documented(lines, number)))
    return results


def scan_audit(path: Path, relative: str | None = None) -> list[dict[str, object]]:
    """Scan a Rust file for unsafe blocks, impls, and fns with category metadata."""
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    if relative is None:
        try:
            relative = path.relative_to(ROOT).as_posix()
        except ValueError:
            relative = path.as_posix()
    cfgs_by_line = _enclosing_cfgs_by_line(lines)
    entries: list[dict[str, object]] = []
    for number, raw in enumerate(lines):
        code = strip_strings(raw)
        kind = None
        ok = False
        if UNSAFE_IMPL.search(code):
            kind = "impl"
            ok = documented(lines, number)
        elif UNSAFE_BLOCK.search(code):
            kind = "block"
            ok = documented(lines, number)
        elif UNSAFE_FN.search(code):
            kind = "fn"
            ok = fn_documented(lines, number)
        if kind is None:
            continue
        category = classify_entry(relative, lines, number, cfgs_by_line[number])
        entries.append(
            {
                "line": number + 1,
                "kind": kind,
                "category": category,
                "documented": ok,
            }
        )
    return entries


def rust_files() -> list[Path]:
    files = []
    for directory in SCAN_DIRS:
        base = ROOT / directory
        if base.is_dir():
            files.extend(sorted(path for path in base.rglob("*.rs") if "target" not in path.parts))
    return files


def build_audit(files: list[Path] | None = None) -> dict[str, object]:
    """Build a structured inventory grouped by category and file."""
    target_files = rust_files() if files is None else files
    by_category: dict[str, dict[str, int]] = {
        cat: {"total": 0, "blocks": 0, "impls": 0, "fns": 0, "undocumented": 0}
        for cat in CATEGORIES
    }
    by_file: list[dict[str, object]] = []
    totals = {
        "total": 0,
        "blocks": 0,
        "impls": 0,
        "fns": 0,
        "undocumented_blocks_and_impls": 0,
        "undocumented_fns": 0,
    }
    missing: list[str] = []

    for path in target_files:
        try:
            relative = path.relative_to(ROOT).as_posix()
        except ValueError:
            relative = path.as_posix()
        entries = scan_audit(path, relative=relative)
        if not entries:
            continue

        file_categories: dict[str, int] = {}
        file_blocks = 0
        file_impls = 0
        file_fns = 0
        file_undoc = 0

        for entry in entries:
            kind = str(entry["kind"])
            cat = str(entry["category"])
            ok = bool(entry["documented"])
            line = int(entry["line"])

            totals["total"] += 1
            by_category[cat]["total"] += 1
            file_categories[cat] = file_categories.get(cat, 0) + 1

            if kind == "block":
                totals["blocks"] += 1
                by_category[cat]["blocks"] += 1
                file_blocks += 1
                if not ok:
                    totals["undocumented_blocks_and_impls"] += 1
                    by_category[cat]["undocumented"] += 1
                    file_undoc += 1
                    missing.append(f"{relative}:{line} unsafe block has no SAFETY: comment")
            elif kind == "impl":
                totals["impls"] += 1
                by_category[cat]["impls"] += 1
                file_impls += 1
                if not ok:
                    totals["undocumented_blocks_and_impls"] += 1
                    by_category[cat]["undocumented"] += 1
                    file_undoc += 1
                    missing.append(f"{relative}:{line} unsafe impl has no SAFETY: comment")
            elif kind == "fn":
                totals["fns"] += 1
                by_category[cat]["fns"] += 1
                file_fns += 1
                if not ok:
                    totals["undocumented_fns"] += 1
                    by_category[cat]["undocumented"] += 1
                    file_undoc += 1

        by_file.append(
            {
                "file": relative,
                "total": len(entries),
                "blocks": file_blocks,
                "impls": file_impls,
                "fns": file_fns,
                "undocumented": file_undoc,
                "categories": file_categories,
                "entries": entries,
            }
        )

    return {
        "totals": totals,
        "by_category": by_category,
        "by_file": by_file,
        "missing": missing,
    }


def format_summary(audit: dict[str, object]) -> str:
    """Format a human-readable summary grouped by category and file."""
    totals = audit["totals"]
    by_category = audit["by_category"]
    by_file = audit["by_file"]

    out: list[str] = []
    out.append("Unsafe inventory by category:")
    for cat in CATEGORIES:
        stats = by_category[cat]
        out.append(
            f"  {cat:<10} total={stats['total']:4d} "
            f"(blocks={stats['blocks']:3d}, impls={stats['impls']:2d}, fns={stats['fns']:2d}, "
            f"undocumented={stats['undocumented']})"
        )

    out.append("")
    out.append("Unsafe inventory by file:")
    for item in sorted(by_file, key=lambda entry: (-int(entry["total"]), str(entry["file"]))):
        cats = ", ".join(f"{k}: {v}" for k, v in sorted(item["categories"].items()))
        out.append(
            f"  {int(item['total']):4d}  {item['file']} "
            f"[blocks={item['blocks']}, impls={item['impls']}, fns={item['fns']}] ({cats})"
        )

    out.append("")
    blocks_and_impls = int(totals["blocks"]) + int(totals["impls"])
    out.append(
        f"{blocks_and_impls} unsafe blocks and impls, "
        f"{totals['undocumented_blocks_and_impls']} without a SAFETY: comment "
        f"({totals['fns']} unsafe fns, {totals['undocumented_fns']} without # Safety)"
    )
    return "\n".join(out)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--list", action="store_true", help="list every unsafe block with its status")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--summary",
        action="store_true",
        help="summarize unsafe blocks, fns, and impls grouped by category and file",
    )
    mode.add_argument(
        "--audit-json",
        action="store_true",
        help="print JSON inventory of unsafe blocks, fns, and impls grouped by file and category",
    )
    args = parser.parse_args(argv)

    if args.audit_json or args.summary:
        audit = build_audit()
        if args.audit_json:
            print(json.dumps({k: v for k, v in audit.items() if k != "missing"}, indent=2))
        else:
            print(format_summary(audit))
        return 1 if audit["totals"]["undocumented_blocks_and_impls"] else 0

    total = 0
    missing = []
    for path in rust_files():
        for line, kind, ok in scan(path):
            total += 1
            relative = path.relative_to(ROOT).as_posix()
            if args.list:
                print(f"{'ok ' if ok else 'MISS'} {relative}:{line} {kind}")
            if not ok:
                missing.append(f"{relative}:{line} unsafe {kind} has no SAFETY: comment")
    if not args.list:
        for finding in missing:
            print(finding)
    print(f"{total} unsafe blocks and impls, {len(missing)} without a SAFETY: comment")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
