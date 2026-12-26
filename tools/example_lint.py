#!/usr/bin/env python3
"""Example-corpus quality gate (issue #509).

Scans the example programs (examples/**/*.program) for workarounds and anti-patterns
that have a first-class replacement in Execute, counts findings per rule, and compares
the counts with the committed baseline tools/example_lint_baseline.json. The ratchet
check fails with exit status 1 when the count of any rule grows, and reports when a
rule's count shrinks. Lower the baseline with --write-baseline (or --update-baseline).

Rules:
  example.hardcoded_tmp      Hardcoded /tmp path inside a string literal.
  example.jq_object_build    jq -n with --arg/--argjson that builds an object literal
                             from bindings. Object literals with references work.
  example.missing_header     Missing `execute 1` header, or a malformed/misplaced
                             `execute <version>` header line.
  example.printf_bind        printf whose only job is to bind a value (`... as NAME`).
  example.printf_json        Raw printf format string constructing JSON text.
  example.shell_out          Shelling out via sh/bash/... -c instead of native
                             commands or applets.
  example.text_concat_chain  Redundant single-part text.concat, or chained text.concat
                             calls sharing the same separator.
  example.text_concat_json   text.concat that builds JSON text from literal parts.
  example.unannotated_allow  `# execute-allow: <rule-id>` comment without a rationale.
  example.unread_binding     `as NAME` binding whose name is never read as a code
                             identifier anywhere else in the same file (approximate).

Suppress one finding with a `# execute-allow: <rule-id> <rationale>` comment on the
same line. For example.unread_binding the existing `lint.unused_binding` allow also
applies. `example.unannotated_allow` cannot suppress itself.

Usage:
  python3 tools/example_lint.py                    check counts against the baseline
  python3 tools/example_lint.py --baseline PATH    check against a specific baseline
  python3 tools/example_lint.py --list             also print every finding
  python3 tools/example_lint.py --json             emit a structured JSON report
  python3 tools/example_lint.py --strict           fail on any finding (ignore baseline)
  python3 tools/example_lint.py --write-baseline   write current counts as the baseline
  python3 tools/example_lint.py --update-baseline  alias for --write-baseline

Exit status: 0 when passing, 1 when a count grew (or any finding under --strict),
2 when the baseline is unusable.
Standard library only.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
RULES = (
    "example.hardcoded_tmp",
    "example.jq_object_build",
    "example.missing_header",
    "example.printf_bind",
    "example.printf_json",
    "example.shell_out",
    "example.text_concat_chain",
    "example.text_concat_json",
    "example.unannotated_allow",
    "example.unread_binding",
)
# Allow comments that also suppress a rule. Keys are rule ids.
ALLOW_ALIASES = {"example.unread_binding": {"lint.unused_binding"}}
# Words that follow `as` as a type or format name rather than a binding.
TYPE_WORDS = {"text", "boolean", "integer", "number", "list", "json", "raw"}

STRING_RE = re.compile(r'"((?:[^"\\]|\\.)*)"')
ALLOW_RE = re.compile(r"execute-allow:\s*([A-Za-z0-9_.]+(?:\s*,\s*[A-Za-z0-9_.]+)*)")
ALLOW_DIRECTIVE_RE = re.compile(
    r"execute-allow:\s*([A-Za-z0-9_.]+(?:\s*,\s*[A-Za-z0-9_.]+)*)(.*)"
)
EXECUTE_HEADER_RE = re.compile(r"^execute\s+(\S+.*)$")
HARDCODED_TMP_RE = re.compile(r"(?<![A-Za-z0-9_.-])/tmp(?:/|$|[^A-Za-z0-9_.-])")
JQ_CALL_RE = re.compile(r'(?:run|then)\s+"?jq"?\s+with\b')
PRINTF_CALL_RE = re.compile(r'(?:run|then)\s+"?printf"?\s+with\b')
JSON_KEY_RE = re.compile(
    r'"[^"\\]*(?:\\.[^"\\]*)*"\s*:\s*(?:["\[{\-0-9]|true\b|false\b|null\b|%[sdifoxX])'
)
SHELL_CALL_RE = re.compile(
    r'(?:run|then|pipe\s+to|listen\s+to)\s+'
    r'(?:"(?:/[A-Za-z0-9_./-]*/)?(sh|bash|zsh|dash|ash|ksh|fish|cmd(?:\.exe)?)"'
    r'|(sh|bash|zsh|dash|ash|ksh|fish|cmd(?:\.exe)?))\s+with\b'
)
POSIX_SHELL_FLAG_RE = re.compile(r"-[aelux]*c[aelux]*")
CONCAT_CALL_RE = re.compile(r'(?:run|then)\s+"?text\.concat"?\s+with\b')
PARTS_KEYWORD_RE = re.compile(r"\bparts\s*\[")
SEPARATOR_RE = re.compile(r'\bseparator\s+"((?:[^"\\]|\\.)*)"')
BIND_AS_RE = re.compile(r"\bas\s+([A-Za-z_][A-Za-z0-9_]*)\b")
BIND_TAIL_RE = re.compile(r"\bas\s+([A-Za-z_][A-Za-z0-9_]*)\s*$")
IDENT_RE = re.compile(r"\b[A-Za-z_][A-Za-z0-9_]*\b")


def split_comment(line: str) -> tuple[str, str]:
    """Split a line into (code, comment). A # inside a string literal is not a comment."""
    in_string = False
    i = 0
    while i < len(line):
        ch = line[i]
        if in_string:
            if ch == "\\":
                i += 2
                continue
            if ch == '"':
                in_string = False
        elif ch == '"':
            in_string = True
        elif ch == "#":
            return line[:i], line[i:]
        i += 1
    return line, ""


def string_literals(code: str) -> list[str]:
    return STRING_RE.findall(code)


def unescape_literal(lit: str) -> str:
    """Best-effort unescape of a double-quoted Execute string literal."""
    return (
        lit.replace(r"\\", "\x00")
        .replace(r'\"', '"')
        .replace(r"\n", "\n")
        .replace(r"\t", "\t")
        .replace(r"\r", "\r")
        .replace("\x00", "\\")
    )


def _extract_bracket_items(text: str, open_index: int) -> list[str] | None:
    """Parse top-level comma-separated items starting at `[` at open_index."""
    if open_index < 0 or open_index >= len(text) or text[open_index] != "[":
        return None
    items: list[str] = []
    depth = 0
    in_string = False
    start = open_index + 1
    i = open_index
    while i < len(text):
        ch = text[i]
        if in_string:
            if ch == "\\":
                i += 2
                continue
            if ch == '"':
                in_string = False
        elif ch == '"':
            in_string = True
        elif ch == "[":
            depth += 1
        elif ch == "]":
            depth -= 1
            if depth == 0:
                tail = text[start:i].strip()
                if tail:
                    items.append(tail)
                return items
        elif ch == "," and depth == 1:
            items.append(text[start:i].strip())
            start = i + 1
        i += 1
    return None


def is_jq_object_build(code: str) -> bool:
    if not JQ_CALL_RE.search(code):
        return False
    literals = string_literals(code)
    return (
        "-n" in literals
        and any(lit in ("--arg", "--argjson") for lit in literals)
        and any("{" in lit for lit in literals)
    )


def is_printf_bind(code: str) -> bool:
    return bool(PRINTF_CALL_RE.search(code) and BIND_TAIL_RE.search(code.rstrip()))


def is_printf_json(code: str) -> bool:
    if not PRINTF_CALL_RE.search(code):
        return False
    for lit in string_literals(code):
        text = unescape_literal(lit)
        if "{" in text and JSON_KEY_RE.search(text):
            return True
    return False


def is_shell_out(code: str) -> bool:
    match = SHELL_CALL_RE.search(code)
    if not match:
        return False
    shell = (match.group(1) or match.group(2) or "").lower()
    literals = string_literals(code)
    if shell in ("cmd", "cmd.exe"):
        return any(lit.lower() in ("/c", "/k") for lit in literals)
    return any(
        lit == "--command" or POSIX_SHELL_FLAG_RE.fullmatch(lit) is not None
        for lit in literals
    )


def is_text_concat_json(code: str) -> bool:
    if not CONCAT_CALL_RE.search(code):
        return False
    return any("{" in lit or '\\"' in lit for lit in string_literals(code))


def parse_text_concat(code: str) -> tuple[list[str], str, str | None] | None:
    """Return (part_exprs, separator, bound_name) for a text.concat line, or None."""
    if not CONCAT_CALL_RE.search(code):
        return None
    parts_match = PARTS_KEYWORD_RE.search(code)
    if not parts_match:
        return None
    items = _extract_bracket_items(code, parts_match.end() - 1)
    if items is None:
        return None
    sep_match = SEPARATOR_RE.search(code)
    separator = sep_match.group(1) if sep_match else ""
    bind_match = BIND_TAIL_RE.search(code.rstrip())
    bound = bind_match.group(1) if bind_match else None
    return items, separator, bound


def is_hardcoded_tmp(code: str) -> bool:
    return any(HARDCODED_TMP_RE.search(lit) for lit in string_literals(code))


def is_unannotated_allow(comment: str) -> bool:
    if not comment:
        return False
    for match in ALLOW_DIRECTIVE_RE.finditer(comment):
        rationale = match.group(2).strip().lstrip("-:;–—").strip()
        if not rationale:
            return True
    return False


def binding_names(code: str) -> list[str]:
    """Names bound by `as NAME` on one statement line. accept lines declare types only."""
    if code.lstrip().startswith("accept "):
        return []
    return [m for m in BIND_AS_RE.findall(code) if m not in TYPE_WORDS]


def allowed(rule: str, comment: str) -> bool:
    if rule == "example.unannotated_allow":
        return False
    ids = {rule} | ALLOW_ALIASES.get(rule, set())
    for group in ALLOW_RE.findall(comment):
        for found in group.split(","):
            if found.strip() in ids:
                return True
    return False


def analyze_text(rel_path: str, text: str) -> list[dict]:
    """Return findings for one program: dicts with rule, path, line and text."""
    lines = text.splitlines()
    code_lines = [split_comment(line) for line in lines]
    # Identifier reads: code outside string literals and comments, counted per file.
    read_counts: dict[str, int] = {}
    for code, _comment in code_lines:
        for ident in IDENT_RE.findall(STRING_RE.sub('""', code)):
            read_counts[ident] = read_counts.get(ident, 0) + 1
    bindings: dict[str, int] = {}
    sites: list[tuple[int, str]] = []
    for index, (code, _comment) in enumerate(code_lines):
        for name in binding_names(code):
            bindings[name] = bindings.get(name, 0) + 1
            sites.append((index, name))

    findings: list[dict] = []

    def add(rule: str, index: int) -> None:
        comment = code_lines[index][1]
        if allowed(rule, comment):
            return
        findings.append(
            {"rule": rule, "path": rel_path, "line": index + 1, "text": lines[index].strip()}
        )

    # Track `execute 1` header presence and placement.
    first_stmt_idx: int | None = None
    header_indices: list[int] = []
    for index, (code, _comment) in enumerate(code_lines):
        stripped = code.strip()
        if not stripped:
            continue
        if first_stmt_idx is None:
            first_stmt_idx = index
        if EXECUTE_HEADER_RE.match(stripped):
            header_indices.append(index)

    if first_stmt_idx is not None:
        first_stripped = code_lines[first_stmt_idx][0].strip()
        if first_stripped == "execute 1":
            for extra_idx in header_indices[1:]:
                add("example.missing_header", extra_idx)
        elif EXECUTE_HEADER_RE.match(first_stripped):
            add("example.missing_header", first_stmt_idx)
            for extra_idx in header_indices[1:]:
                add("example.missing_header", extra_idx)
        elif header_indices:
            for extra_idx in header_indices:
                add("example.missing_header", extra_idx)
        else:
            if not (
                allowed("example.missing_header", code_lines[0][1])
                or allowed("example.missing_header", code_lines[first_stmt_idx][1])
            ):
                findings.append(
                    {
                        "rule": "example.missing_header",
                        "path": rel_path,
                        "line": 1,
                        "text": lines[0].strip(),
                    }
                )

    concat_by_bound: dict[str, str] = {}
    for index, (code, comment) in enumerate(code_lines):
        if is_hardcoded_tmp(code):
            add("example.hardcoded_tmp", index)
        if is_jq_object_build(code):
            add("example.jq_object_build", index)
        if is_printf_bind(code):
            add("example.printf_bind", index)
        if is_printf_json(code):
            add("example.printf_json", index)
        if is_shell_out(code):
            add("example.shell_out", index)
        if is_text_concat_json(code):
            add("example.text_concat_json", index)
        if is_unannotated_allow(comment):
            add("example.unannotated_allow", index)

        concat = parse_text_concat(code)
        if concat is not None:
            parts, separator, bound = concat
            single_part = len(parts) == 1
            chained = False
            if not single_part:
                for part in parts:
                    for ident in IDENT_RE.findall(STRING_RE.sub('""', part)):
                        if (
                            ident != bound
                            and ident in concat_by_bound
                            and concat_by_bound[ident] == separator
                        ):
                            chained = True
                            break
                    if chained:
                        break
            if single_part or chained:
                add("example.text_concat_chain", index)
            if bound:
                concat_by_bound[bound] = separator

    for index, name in sites:
        # Every identifier occurrence is a binding site: nothing reads the name.
        if read_counts.get(name, 0) == bindings[name]:
            add("example.unread_binding", index)
    return sorted(findings, key=lambda f: (f["path"], f["line"], f["rule"]))


def scan_tree(root: Path) -> tuple[list[dict], int]:
    corpus = root / "examples"
    findings: list[dict] = []
    if not corpus.is_dir():
        return findings, 0
    paths = sorted(corpus.rglob("*.program"))
    for path in paths:
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        findings.extend(analyze_text(rel, text))
    return findings, len(paths)


def lint_tree(root: Path) -> list[dict]:
    findings, _files_scanned = scan_tree(root)
    return findings


def count_by_rule(findings: list[dict]) -> dict[str, int]:
    counts = {rule: 0 for rule in RULES}
    for finding in findings:
        counts[finding["rule"]] += 1
    return counts


def load_baseline(path: Path) -> dict[str, int]:
    data = json.loads(path.read_text(encoding="utf-8"))
    counts = data["counts"]
    if not isinstance(counts, dict) or not all(
        isinstance(v, int) and not isinstance(v, bool) for v in counts.values()
    ):
        raise ValueError("baseline counts must map rule ids to integers")
    return {rule: int(counts.get(rule, 0)) for rule in RULES}


def write_baseline(path: Path, counts: dict[str, int]) -> dict:
    payload = {"version": 1, "corpus": "examples", "counts": counts}
    text = json.dumps(payload, indent=2, sort_keys=True) + "\n"
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(text)
    return payload


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Example-corpus quality gate (issue #509).")
    parser.add_argument("--root", type=Path, default=REPO_ROOT, help="repository root")
    parser.add_argument("--baseline", type=Path, default=None, help="baseline JSON path")
    parser.add_argument("--list", action="store_true", help="print every finding")
    parser.add_argument(
        "--json", dest="json_output", action="store_true", help="emit a JSON report"
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="fail with exit 1 on any finding (ignores baseline debt)",
    )
    parser.add_argument(
        "--write-baseline",
        "--update-baseline",
        dest="write_baseline",
        action="store_true",
        help="write current counts as the baseline",
    )
    args = parser.parse_args(argv)

    root = args.root.resolve()
    baseline_path = args.baseline or root / "tools" / "example_lint_baseline.json"
    findings, files_scanned = scan_tree(root)
    counts = count_by_rule(findings)
    total = sum(counts.values())

    if args.write_baseline:
        payload = write_baseline(baseline_path, counts)
        if args.json_output:
            report = {
                **payload,
                "wrote": baseline_path.as_posix(),
                "files_scanned": files_scanned,
                "total": total,
                "ok": True,
            }
            print(json.dumps(report, indent=2, sort_keys=True))
        else:
            if args.list:
                for finding in findings:
                    print(
                        f"{finding['path']}:{finding['line']}: {finding['rule']}: {finding['text']}"
                    )
            print(f"wrote {baseline_path.as_posix()}")
            for rule in RULES:
                print(f"  {rule} {counts[rule]}")
        return 0

    if args.strict:
        ok = total == 0
        if args.json_output:
            report = {
                "version": 1,
                "corpus": "examples",
                "files_scanned": files_scanned,
                "counts": counts,
                "total": total,
                "baseline": None,
                "grew": [rule for rule in RULES if counts[rule] > 0],
                "shrank": [],
                "strict": True,
                "ok": ok,
                "findings": findings,
            }
            print(json.dumps(report, indent=2, sort_keys=True))
        else:
            if args.list:
                for finding in findings:
                    print(
                        f"{finding['path']}:{finding['line']}: {finding['rule']}: {finding['text']}"
                    )
            for rule in RULES:
                status = "ok" if counts[rule] == 0 else "FAIL"
                print(f"{rule:26} {counts[rule]:5}  {status}")
            if not ok:
                print(
                    f"example_lint: strict mode found {total} issue(s)",
                    file=sys.stderr,
                )
        return 0 if ok else 1

    try:
        baseline = load_baseline(baseline_path)
    except (OSError, ValueError, KeyError) as error:
        if args.json_output:
            print(
                json.dumps(
                    {
                        "version": 1,
                        "corpus": "examples",
                        "ok": False,
                        "error": f"cannot read baseline {baseline_path}: {error}",
                    },
                    indent=2,
                    sort_keys=True,
                )
            )
        else:
            print(f"example_lint: cannot read baseline {baseline_path}: {error}", file=sys.stderr)
            print("example_lint: create it with --write-baseline", file=sys.stderr)
        return 2

    grew: list[str] = []
    shrank: list[str] = []
    for rule in RULES:
        now, was = counts[rule], baseline[rule]
        if now > was:
            grew.append(rule)
        elif now < was:
            shrank.append(rule)
    ok = not grew

    if args.json_output:
        report = {
            "version": 1,
            "corpus": "examples",
            "files_scanned": files_scanned,
            "counts": counts,
            "total": total,
            "baseline": baseline,
            "grew": grew,
            "shrank": shrank,
            "strict": False,
            "ok": ok,
            "findings": findings,
        }
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        if args.list:
            for finding in findings:
                print(f"{finding['path']}:{finding['line']}: {finding['rule']}: {finding['text']}")
        for rule in RULES:
            now, was = counts[rule], baseline[rule]
            status = "ok"
            if now > was:
                status = "GREW"
            elif now < was:
                status = "lower: run --write-baseline"
            print(f"{rule:26} {now:5} baseline {was:5}  {status}")
        if shrank and not grew:
            print(
                "example_lint: baseline debt shrank for: "
                + ", ".join(shrank)
                + "; run --write-baseline to lock it in"
            )
        if grew:
            print("example_lint: finding count grew for: " + ", ".join(grew), file=sys.stderr)
            print(
                "example_lint: fix the new examples or add an annotated # execute-allow comment",
                file=sys.stderr,
            )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.stdout.reconfigure(errors="backslashreplace")
    sys.exit(main())
