#!/usr/bin/env python3
"""Estimate the token cost of Omarchy ports relative to their Bash originals.

Each directory under examples/omarchy-ports that holds both original.sh and
port.program is one pair. Both Bash (original.sh) and Execute (port.program)
use `#` as their line-comment delimiter. Three deterministic byte views are
recorded so raw vs stripped ratios stay explicit and consistent:

  raw       exact UTF-8 bytes of the file as committed (includes shebang,
            license headers, comments, and blank lines)
  stripped  blank lines and full-line `#` comments (including the shebang)
            removed; remaining lines keep their indentation and are joined
            with LF plus a single trailing LF when non-empty (strip_text)
  code      same as stripped, plus quote-aware inline `# ...` comments
            removed (where `#` is preceded by whitespace and outside single
            or double quotes, honoring backslash escapes outside single
            quotes) so lint suppressions like `# execute-allow: ...` are not
            counted as executable code (strip_inline_comments)

Note on the issue #500 byte-ratio mismatch (3.34 vs 3.66):
  When #500 was filed at 35483ce, the ports had no inline `# execute-allow:`
  comments, and counts were reported without a trailing LF (e.g.
  omarchy-toggle-enabled 48 -> 412, omarchy-hyprland-toggle-enabled 57 -> 425,
  omarchy-update-user-notify 32 -> 165). Later commits replaced end-of-block
  workarounds with long inline `# execute-allow: ...` directives in 11 ports,
  lifting full-line-stripped byte ratios to a median of 3.66 while leaving the
  inline-stripped aggregate ratio noticeably lower.

Two deterministic proxies are measured on stripped (and code) text:

  bytes   UTF-8 bytes of the text
  tokens  word runs ([A-Za-z0-9_]+) plus each other non-space character

These proxies are an offline approximation of a model tokenizer, not a count from
one. Ratios are port / original. The median of the per-port token ratios is the
primary ratchet metric; when a baseline JSON also carries median_byte_ratio,
both medians are gated. Standard library only.

Usage:
  python tools/token_cost.py [--root DIR] [--json PATH] [--baseline PATH]
                             [--write-baseline PATH] [--tolerance FLOAT]
                             [--max-median-token-ratio FLOAT]

--root                    directory of port pairs (default: examples/omarchy-ports)
--json                    write per-port rows, summary, strip_rule, and
                          top_contributors as JSON
--baseline                JSON file with "median_token_ratio" (and optionally
                          "median_byte_ratio"); exit 1 when a current median
                          exceeds baseline + tolerance
--write-baseline          write the current summary metrics as a baseline JSON
                          file (exact floats so --tolerance 0 round-trips)
--tolerance               non-negative ratchet slack added to baseline medians
                          (default: 0.005)
--max-median-token-ratio  optional hard ceiling on median_token_ratio; exit 1
                          when exceeded
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import statistics
import sys
from pathlib import Path

ROOT = Path(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_ROOT = ROOT / "examples" / "omarchy-ports"
RATCHET_SLACK = 0.005
WORD_OR_CHAR = re.compile(r"[A-Za-z0-9_]+|[^\sA-Za-z0-9_]")

STRIP_RULE = {
    "comment_delimiter": "#",
    "languages": ("bash", "execute"),
    "raw": "Unaltered UTF-8 bytes including shebang, headers, comments, and blank lines.",
    "stripped": (
        "Drop blank lines and full-line '#' comments (including shebang); "
        "preserve indentation; join with LF and append a trailing LF when non-empty."
    ),
    "code": (
        "Same as stripped, plus drop quote-aware inline '#' comments preceded by "
        "whitespace (honoring single quotes, double quotes, and backslash escapes "
        "outside single quotes) and trim trailing whitespace on kept lines."
    ),
}

# Ordered construct patterns used for top-contributors analysis on port.program.
# `source` selects whether a pattern scans `stripped` (to capture inline directives)
# or `code` (so inline comments never inflate code construct counts).
CONSTRUCT_SPECS: tuple[tuple[str, str, str, re.Pattern[str]], ...] = (
    (
        "with_and_clause",
        "code",
        "`with ... and ...` chained clauses",
        re.compile(r"\bwith\b.+\band\b"),
    ),
    (
        "run_with_arguments",
        "code",
        "`run ... with arguments ...` command invocations",
        re.compile(r"\brun\s+.*\bwith\s+arguments\b"),
    ),
    (
        "inline_execute_allow",
        "stripped",
        "inline `# execute-allow: ...` lint suppressions",
        re.compile(r"#\s*execute-allow:.*$"),
    ),
    (
        "and_keep_status",
        "code",
        "`and keep status as <name>` status bindings",
        re.compile(r"\band\s+keep\s+status\s+as\s+\w+"),
    ),
    (
        "accept_arguments_list",
        "code",
        "`accept <name> as list of text from arguments` boilerplate",
        re.compile(r"^\s*accept\s+\S+\s+as\s+list\s+of\s+text\s+from\s+arguments\b.*$"),
    ),
    (
        "accept_env",
        "code",
        "`accept ... from [public] environment ...` declarations",
        re.compile(r"^\s*accept\s+.*\bfrom\s+(?:public\s+)?environment\b.*$"),
    ),
    (
        "accept_other",
        "code",
        "other `accept ...` input declarations",
        re.compile(
            r"^\s*accept\s+(?!.*\bfrom\s+(?:public\s+)?environment\b)"
            r"(?!\S+\s+as\s+list\s+of\s+text\s+from\s+arguments\b).*$"
        ),
    ),
    (
        "exit_with_status",
        "code",
        "`exit with status ...` explicit exits",
        re.compile(r"^\s*exit\s+with\s+status\b.*$"),
    ),
    (
        "text_trim_final_lf",
        "code",
        "`text.trim_final_lf` command-substitution trimming",
        re.compile(r"\btext\.trim_final_lf\b"),
    ),
    (
        "header_execute_1",
        "code",
        "`execute 1` version header boilerplate",
        re.compile(r"^\s*execute\s+1\b.*$"),
    ),
    (
        "if_run_test",
        "code",
        "`if run \"test\" with arguments ...` file/predicate checks",
        re.compile(r'^\s*if\s+run\s+"test"\s+with\s+arguments\b.*$'),
    ),
    (
        "text_concat",
        "code",
        "`text.concat` path/string construction",
        re.compile(r"\btext\.concat\b"),
    ),
    (
        "use_bytes",
        "code",
        "`use bytes ...` explicit byte-output routing",
        re.compile(r"^\s*use\s+bytes\b.*$"),
    ),
    (
        "use_value",
        "code",
        "`use value ...` explicit value-output routing",
        re.compile(r"^\s*use\s+value\b.*$"),
    ),
    (
        "and_discard_stderr",
        "code",
        "`and discard stderr` stream suppression",
        re.compile(r"\band\s+discard\s+stderr\b"),
    ),
)


def strip_text(text: str) -> str:
    """Drop blank lines and full-line comments (including the shebang)."""
    kept = [
        line
        for line in text.splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    return "\n".join(kept) + ("\n" if kept else "")


def strip_inline_comments(text: str) -> str:
    """Drop blank lines, full-line comments, and quote-aware inline `#` comments.

    Applies identically to Bash (`original.sh`) and Execute (`port.program`),
    both of which use `#` as their line-comment delimiter.
    """
    kept: list[str] = []
    for line in text.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        in_single = False
        in_double = False
        escaped = False
        cut = len(line)
        for idx, ch in enumerate(line):
            if escaped:
                escaped = False
                continue
            if ch == "\\" and not in_single:
                escaped = True
                continue
            if ch == "'" and not in_double:
                in_single = not in_single
            elif ch == '"' and not in_single:
                in_double = not in_double
            elif ch == "#" and not in_single and not in_double:
                if idx == 0 or line[idx - 1].isspace():
                    cut = idx
                    break
        cleaned = line[:cut].rstrip()
        if cleaned.strip():
            kept.append(cleaned)
    return "\n".join(kept) + ("\n" if kept else "")


def _count_bytes_and_tokens(text: str) -> tuple[int, int]:
    return len(text.encode("utf-8")), len(WORD_OR_CHAR.findall(text))


def measure_raw(text: str) -> int:
    """Return raw UTF-8 byte length before any stripping."""
    return len(text.encode("utf-8"))


def measure(text: str) -> tuple[int, int]:
    """Return (bytes, tokens) for the stripped text."""
    return _count_bytes_and_tokens(strip_text(text))


def measure_code(text: str) -> tuple[int, int]:
    """Return (bytes, tokens) after stripping full-line and inline comments."""
    return _count_bytes_and_tokens(strip_inline_comments(text))


def find_pairs(root: Path) -> list[tuple[str, Path, Path]]:
    pairs = []
    for child in sorted(root.iterdir()):
        original = child / "original.sh"
        port = child / "port.program"
        if child.is_dir() and original.is_file() and port.is_file():
            pairs.append((child.name, original, port))
    return pairs


def ratio(numerator: int, denominator: int, name: str) -> float:
    if denominator == 0:
        raise ValueError(f"{name}: the original has no code after stripping comments")
    return numerator / denominator


def report(root: Path) -> list[dict]:
    rows = []
    for name, original, port in find_pairs(root):
        orig_text = original.read_bytes().decode("utf-8")
        port_text = port.read_bytes().decode("utf-8")
        orig_raw_bytes = measure_raw(orig_text)
        port_raw_bytes = measure_raw(port_text)
        orig_bytes, orig_tokens = measure(orig_text)
        port_bytes, port_tokens = measure(port_text)
        orig_code_bytes, orig_code_tokens = measure_code(orig_text)
        port_code_bytes, port_code_tokens = measure_code(port_text)
        rows.append(
            {
                "name": name,
                "original_raw_bytes": orig_raw_bytes,
                "port_raw_bytes": port_raw_bytes,
                "raw_byte_ratio": ratio(port_raw_bytes, orig_raw_bytes, name),
                "original_bytes": orig_bytes,
                "port_bytes": port_bytes,
                "byte_ratio": ratio(port_bytes, orig_bytes, name),
                "original_code_bytes": orig_code_bytes,
                "port_code_bytes": port_code_bytes,
                "code_byte_ratio": ratio(port_code_bytes, orig_code_bytes, name),
                "original_tokens": orig_tokens,
                "port_tokens": port_tokens,
                "token_ratio": ratio(port_tokens, orig_tokens, name),
                "original_code_tokens": orig_code_tokens,
                "port_code_tokens": port_code_tokens,
                "code_token_ratio": ratio(port_code_tokens, orig_code_tokens, name),
            }
        )
    return rows


def summarize(rows: list[dict]) -> dict:
    if not rows:
        raise ValueError("no port pairs found")
    summary = {
        "scripts": len(rows),
        "median_byte_ratio": statistics.median(r["byte_ratio"] for r in rows),
        "median_token_ratio": statistics.median(r["token_ratio"] for r in rows),
        "aggregate_token_ratio": ratio(
            sum(r["port_tokens"] for r in rows),
            sum(r["original_tokens"] for r in rows),
            "aggregate",
        ),
    }
    if all("port_bytes" in r and "original_bytes" in r for r in rows):
        summary["aggregate_byte_ratio"] = ratio(
            sum(r["port_bytes"] for r in rows),
            sum(r["original_bytes"] for r in rows),
            "aggregate_bytes",
        )
    if all("raw_byte_ratio" in r for r in rows):
        summary["median_raw_byte_ratio"] = statistics.median(
            r["raw_byte_ratio"] for r in rows
        )
        summary["aggregate_raw_byte_ratio"] = ratio(
            sum(r["port_raw_bytes"] for r in rows),
            sum(r["original_raw_bytes"] for r in rows),
            "aggregate_raw_bytes",
        )
    if all("code_byte_ratio" in r for r in rows):
        summary["median_code_byte_ratio"] = statistics.median(
            r["code_byte_ratio"] for r in rows
        )
        summary["aggregate_code_byte_ratio"] = ratio(
            sum(r["port_code_bytes"] for r in rows),
            sum(r["original_code_bytes"] for r in rows),
            "aggregate_code_bytes",
        )
    if all("code_token_ratio" in r for r in rows):
        summary["median_code_token_ratio"] = statistics.median(
            r["code_token_ratio"] for r in rows
        )
        summary["aggregate_code_token_ratio"] = ratio(
            sum(r["port_code_tokens"] for r in rows),
            sum(r["original_code_tokens"] for r in rows),
            "aggregate_code_tokens",
        )
    return summary


def analyze_contributors(root: Path) -> list[dict]:
    """Identify which Execute constructs contribute the most bytes/tokens across ports."""
    pairs = find_pairs(root)
    if not pairs:
        raise ValueError("no port pairs found")

    port_views: dict[str, list[str]] = {"stripped": [], "code": []}
    totals = {
        "stripped": {"bytes": 0, "tokens": 0},
        "code": {"bytes": 0, "tokens": 0},
    }
    for _, _, port in pairs:
        port_text = port.read_bytes().decode("utf-8")
        stripped = strip_text(port_text)
        code = strip_inline_comments(port_text)
        port_views["stripped"].append(stripped)
        port_views["code"].append(code)
        sb, st = _count_bytes_and_tokens(stripped)
        cb, ct = _count_bytes_and_tokens(code)
        totals["stripped"]["bytes"] += sb
        totals["stripped"]["tokens"] += st
        totals["code"]["bytes"] += cb
        totals["code"]["tokens"] += ct

    results = []
    for name, source, description, pattern in CONSTRUCT_SPECS:
        count = 0
        files = 0
        matched_bytes = 0
        matched_tokens = 0
        for text in port_views[source]:
            hits = 0
            for line in text.splitlines():
                for match in pattern.finditer(line):
                    hits += 1
                    b, t = _count_bytes_and_tokens(match.group(0))
                    matched_bytes += b
                    matched_tokens += t
            if hits:
                count += hits
                files += 1
        total_b = totals[source]["bytes"]
        total_t = totals[source]["tokens"]
        results.append(
            {
                "name": name,
                "source": source,
                "description": description,
                "count": count,
                "files": files,
                "bytes": matched_bytes,
                "tokens": matched_tokens,
                "share_of_port_bytes": (matched_bytes / total_b) if total_b else 0.0,
                "share_of_port_tokens": (matched_tokens / total_t) if total_t else 0.0,
            }
        )
    results.sort(key=lambda item: (-item["tokens"], -item["bytes"], item["name"]))
    return results


def _validate_non_negative_number(value: object, label: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"{label} must be a finite non-negative number")
    number = float(value)
    if not math.isfinite(number) or number < 0:
        raise ValueError(f"{label} must be a finite non-negative number")
    return number


def build_baseline(summary: dict, tolerance: float = RATCHET_SLACK) -> dict:
    """Build a baseline dictionary preserving full float precision for exact round-trips."""
    _validate_non_negative_number(tolerance, "--tolerance")
    keys = (
        "scripts",
        "median_byte_ratio",
        "median_token_ratio",
        "aggregate_byte_ratio",
        "aggregate_token_ratio",
        "median_raw_byte_ratio",
        "aggregate_raw_byte_ratio",
        "median_code_byte_ratio",
        "aggregate_code_byte_ratio",
        "median_code_token_ratio",
        "aggregate_code_token_ratio",
    )
    payload: dict = {
        "version": 1,
        "corpus": "examples/omarchy-ports",
        "strip_rule": STRIP_RULE,
        "tolerance": tolerance,
    }
    for key in keys:
        if key in summary:
            payload[key] = summary[key]
    return payload


def write_baseline(summary: dict, path: Path, tolerance: float = RATCHET_SLACK) -> None:
    """Write the current summary metrics as a baseline JSON file."""
    path.parent.mkdir(parents=True, exist_ok=True)
    payload = build_baseline(summary, tolerance=tolerance)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def check_baseline(
    summary: dict,
    baseline_path: Path,
    tolerance: float = RATCHET_SLACK,
) -> str | None:
    """Return a failure message when median token or byte ratio grew past the baseline."""
    slack = _validate_non_negative_number(tolerance, "--tolerance")
    data = json.loads(baseline_path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or "median_token_ratio" not in data:
        raise ValueError(f"{baseline_path}: missing required key 'median_token_ratio'")

    failures: list[str] = []
    checks = [("median_token_ratio", "median token ratio")]
    if "median_byte_ratio" in data and "median_byte_ratio" in summary:
        checks.append(("median_byte_ratio", "median byte ratio"))

    for key, label in checks:
        baseline_val = _validate_non_negative_number(data[key], f"{baseline_path}:{key}")
        current_val = _validate_non_negative_number(summary[key], f"summary:{key}")
        if current_val > baseline_val + slack:
            failures.append(
                f"{label} {current_val:.4f} exceeds baseline {baseline_val:.4f} "
                f"(allowed slack {slack})"
            )
    if failures:
        return "; ".join(failures)
    return None


def _round_mapping(mapping: dict) -> dict:
    return {k: (round(v, 4) if isinstance(v, float) else v) for k, v in mapping.items()}


def print_table(rows: list[dict], summary: dict) -> None:
    print(
        f"{'script':<40} {'orig B':>7} {'port B':>7} {'byte x':>7} "
        f"{'orig tok':>9} {'port tok':>9} {'tok x':>7}"
    )
    for r in rows:
        print(
            f"{r['name']:<40} {r['original_bytes']:>7} {r['port_bytes']:>7} "
            f"{r['byte_ratio']:>7.2f} {r['original_tokens']:>9} "
            f"{r['port_tokens']:>9} {r['token_ratio']:>7.2f}"
        )
    print(
        f"scripts {summary['scripts']}  "
        f"median byte ratio {summary['median_byte_ratio']:.2f}  "
        f"median token ratio {summary['median_token_ratio']:.2f}  "
        f"aggregate token ratio {summary['aggregate_token_ratio']:.2f}"
    )
    if "median_raw_byte_ratio" in summary and "median_code_byte_ratio" in summary:
        print(
            f"byte rules (bash/execute '#' comments):  "
            f"raw median {summary['median_raw_byte_ratio']:.2f}  "
            f"stripped median {summary['median_byte_ratio']:.2f} "
            f"(agg {summary['aggregate_byte_ratio']:.2f})  "
            f"inline-stripped median {summary['median_code_byte_ratio']:.2f} "
            f"(agg {summary['aggregate_code_byte_ratio']:.2f}, "
            f"tok agg {summary['aggregate_code_token_ratio']:.2f})"
        )


def print_contributors(contributors: list[dict]) -> None:
    active = [item for item in contributors if item["count"] > 0]
    if not active:
        return
    print("\ntop contributors (port.program; non-exclusive pattern matches):")
    print(
        f"{'construct':<24} {'src':<9} {'hits':>5} {'files':>5} "
        f"{'bytes':>6} {'tokens':>7} {'tok %':>7}"
    )
    for item in active:
        print(
            f"{item['name']:<24} {item['source']:<9} {item['count']:>5} "
            f"{item['files']:>5} {item['bytes']:>6} {item['tokens']:>7} "
            f"{item['share_of_port_tokens'] * 100:>6.1f}%"
        )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--root", type=Path, default=DEFAULT_ROOT)
    parser.add_argument("--json", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--write-baseline", type=Path)
    parser.add_argument("--tolerance", type=float, default=RATCHET_SLACK)
    parser.add_argument("--max-median-token-ratio", type=float)
    args = parser.parse_args(argv)

    try:
        tolerance = _validate_non_negative_number(args.tolerance, "--tolerance")
        max_token_ratio = None
        if args.max_median_token_ratio is not None:
            max_token_ratio = _validate_non_negative_number(
                args.max_median_token_ratio, "--max-median-token-ratio"
            )
        rows = report(args.root)
        summary = summarize(rows)
        contributors = analyze_contributors(args.root)
    except (OSError, ValueError) as exc:
        print(f"token_cost: {exc}", file=sys.stderr)
        return 2

    print_table(rows, summary)
    print_contributors(contributors)

    if args.json:
        payload = {
            "strip_rule": STRIP_RULE,
            "summary": _round_mapping(summary),
            "rows": [_round_mapping(r) for r in rows],
            "top_contributors": [_round_mapping(c) for c in contributors],
        }
        args.json.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    if args.write_baseline:
        try:
            write_baseline(summary, args.write_baseline, tolerance=tolerance)
        except (OSError, ValueError) as exc:
            print(f"token_cost: {exc}", file=sys.stderr)
            return 2

    failures: list[str] = []
    if args.baseline:
        try:
            failure = check_baseline(summary, args.baseline, tolerance=tolerance)
        except (OSError, ValueError, KeyError, json.JSONDecodeError) as exc:
            print(f"token_cost: {exc}", file=sys.stderr)
            return 2
        if failure:
            failures.append(failure)

    if max_token_ratio is not None and summary["median_token_ratio"] > max_token_ratio:
        failures.append(
            f"median token ratio {summary['median_token_ratio']:.4f} exceeds "
            f"--max-median-token-ratio {max_token_ratio:.4f}"
        )

    if failures:
        print(f"token_cost: RATCHET FAILED: {'; '.join(failures)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
