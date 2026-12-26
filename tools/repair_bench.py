#!/usr/bin/env python3
"""Model-free repair benchmark (issue #502).

Mutates the checking example programs (and optionally evaluates the structured
foreign-construct catalog from `tools/foreign_constructs.json`) with mistakes a
model is likely to make, runs `execute check --json` and `execute check --fix --json`
on each mutated copy, and scores how well the diagnostics drive repair:

  detection       the mutated program fails check
  localisation    the first diagnostic's span covers the mutated token
  specificity     the first diagnostic has a specific code (not check_failed or parse.syntax)
  fix_proposed    at least one diagnostic proposed a machine fix (or --fix applied one)
  repair_rate     `check --fix` left the program passing check with no error diagnostics
  cascade         diagnostics per mutation (lower is better)

The mutation taxonomy is versioned (TAXONOMY_VERSION). Mutations are chosen with a
fixed seed, so a run is reproducible. Only the standard library is used.

Usage:
  python tools/repair_bench.py --execute PATH/TO/execute [--seed 502] [--max-mutations 3]
      [--corpus examples] [--foreign-constructs tools/foreign_constructs.json]
      [--include-catalog] [--kinds k1,k2] [--no-fix] [--dry-run]
      [--min-repair-rate 0.0] [--min-detection-rate 0.0]
      [--format text|json|markdown] [--report OUT.json] [--markdown OUT.md]
      [--baseline BASE.json] [--write-baseline BASE.json]

Exit status: 0 when every metric holds its baseline/thresholds (or none are given,
or --dry-run is used), 1 when a metric regressed against the baseline or fell below a
ratchet threshold, 2 on usage or I/O errors.
"""

from __future__ import annotations

import argparse
import json
import random
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

PROTOCOL = "execute.repair-bench/1"
SCHEMA = "execute.repair_bench.v1"
FOREIGN_CONSTRUCTS_SCHEMA = "execute.foreign_constructs.v1"
TAXONOMY_VERSION = 2
DEFAULT_SEED = 502
DEFAULT_MAX_MUTATIONS = 3
DEFAULT_TIMEOUT = 60
GENERIC_CODES = frozenset({"check_failed", "parse.syntax"})
# Metrics where a larger number is better. diagnostics_per_mutation is a cascade count.
HIGHER_IS_BETTER = ("detection_rate", "localisation_rate", "specificity_rate", "repair_rate")
LOWER_IS_BETTER = ("diagnostics_per_mutation",)

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CORPUS = ROOT / "examples"
DEFAULT_FOREIGN_CONSTRUCTS = ROOT / "tools" / "foreign_constructs.json"

_APPLIED_FIXES_RE = re.compile(r"applied\s+(\d+)\s+machine\s+fix\(es\)")

CheckerFn = Callable[[Path, int], tuple[bool, list[dict]]]
FixerFn = Callable[[Path, int], tuple[bool, list[dict], int, str]]


@dataclass(frozen=True)
class ForeignConstruct:
    """One entry loaded from tools/foreign_constructs.json."""

    id: str
    code: str
    pattern: str
    execute_form: str
    message_contains: str
    example: str
    fixable: bool
    expected_fix: str | None
    checks_after_fix: bool


@dataclass(frozen=True)
class EditSite:
    """A single span edit in the original program text.

    Replaces [edit_start, edit_end) with `replacement`. The highlighted window starts
    at `window_start` (shifted by earlier edits). For pure deletions with no explicit
    `highlight_len`, the window covers up to the first character after the deletion,
    matching `apply_sites`.
    """

    window_start: int
    edit_start: int
    edit_end: int
    replacement: str = ""
    highlight_len: int | None = None


@dataclass(frozen=True)
class Mutation:
    """One entry of the taxonomy.

    `find(text)` returns deletion sites as (window_start, cut_start, cut_end) character
    offsets in the original text: the window starts at window_start, the text in
    [cut_start, cut_end) is removed, and the character at cut_start after the removal
    is the one the diagnostic should point at.

    Replacement mutations may supply `find_edits(text) -> list[EditSite]`.
    """

    kind: str
    description: str
    find: Callable[[str], list[tuple[int, int, int]]]
    code: str = ""
    find_edits: Callable[[str], list[EditSite]] | None = None


def load_foreign_constructs(path: Path = DEFAULT_FOREIGN_CONSTRUCTS) -> list[ForeignConstruct]:
    """Loads and validates the foreign-construct catalog JSON."""
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"{path}: expected top-level JSON object")
    schema = raw.get("schema")
    if schema != FOREIGN_CONSTRUCTS_SCHEMA:
        raise ValueError(
            f"{path}: unexpected schema {schema!r}, expected {FOREIGN_CONSTRUCTS_SCHEMA!r}"
        )
    items = raw.get("constructs")
    if not isinstance(items, list):
        raise ValueError(f"{path}: expected 'constructs' list")
    constructs: list[ForeignConstruct] = []
    seen_ids: set[str] = set()
    for index, entry in enumerate(items):
        if not isinstance(entry, dict):
            raise ValueError(f"{path}: construct[{index}] must be an object")
        for key in ("id", "code", "pattern", "execute_form", "message_contains", "example"):
            if not isinstance(entry.get(key), str) or not entry[key]:
                raise ValueError(f"{path}: construct[{index}] missing non-empty string field {key!r}")
        cid = entry["id"]
        if cid in seen_ids:
            raise ValueError(f"{path}: duplicate construct id {cid!r}")
        seen_ids.add(cid)
        expected_fix = entry.get("expected_fix")
        if expected_fix is not None and not isinstance(expected_fix, str):
            raise ValueError(f"{path}: construct[{index}] expected_fix must be string or null")
        constructs.append(
            ForeignConstruct(
                id=cid,
                code=entry["code"],
                pattern=entry["pattern"],
                execute_form=entry["execute_form"],
                message_contains=entry["message_contains"],
                example=entry["example"],
                fixable=bool(entry.get("fixable", False)),
                expected_fix=expected_fix,
                checks_after_fix=bool(entry.get("checks_after_fix", False)),
            )
        )
    return constructs


# `then save to "PATH"`: the model drops the `to`. Matches the statement on any line,
# with any indentation, and only when a quoted path follows the `to`.
_DROP_SAVE_TO = re.compile(r'\bthen save to (?=")')
_DROP_APPEND_TO = re.compile(r'\bthen append to (?=")')
_APPLET_CALL = re.compile(r"\b(?:run|then)\s+([a-z][a-z0-9_]*)\.([a-z][a-z0-9_]*)\b")
_PARAM_CALL = re.compile(r"\b(?:run|then)\s+[a-z][a-z0-9_]*\.[a-z][a-z0-9_]*\s+with\s+([a-z][a-z0-9_]*)\s+")
_SUFFIX_UNIT = (
    r"(?:discard stderr|timeout\s+\S+|keep status as\s+[A-Za-z_][A-Za-z0-9_]*"
    r"|keep result as\s+[A-Za-z_][A-Za-z0-9_]*|keep secret|cache\s+\S+|retry\s+\S+)"
)
_TWO_SUFFIXES = re.compile(rf"\band\s+({_SUFFIX_UNIT})\s+and\s+({_SUFFIX_UNIT})")
_FOREIGN_ELIF = re.compile(r"(?m)^[ \t]*(otherwise if)\b")
_FOREIGN_ELSE = re.compile(r"(?m)^[ \t]*(otherwise)[ \t]*$")
_FOREIGN_FOR_IN = re.compile(r"(?m)^[ \t]*(for each) [A-Za-z_][A-Za-z0-9_]* in\b")
_FOREIGN_ASSIGNMENT = re.compile(r"(?m)^([ \t]*)use value (.+?) as ([A-Za-z_][A-Za-z0-9_]*)[ \t]*$")
_FOREIGN_REDIRECT_SAVE = re.compile(r'\n[ \t]*then save to ("[^"\n]*")')
_FOREIGN_REDIRECT_APPEND = re.compile(r'\n[ \t]*then append to ("[^"\n]*")')
_FOREIGN_DISCARD_STDERR = re.compile(r"\band discard stderr\b")
_FOREIGN_STDERR_FILE = re.compile(r'\band stderr to ("[^"\n]*")')
_FOREIGN_PIPE = re.compile(r'\n[ \t]*pipe to ("[^"\n]*")')
_FOREIGN_TYPE_TEXT = re.compile(r"(?m)^[ \t]*accept[ \t]+[A-Za-z_][A-Za-z0-9_]*[ \t]+as[ \t]+(text)\b")
_FOREIGN_TYPE_INT = re.compile(r"(?m)^[ \t]*accept[ \t]+[A-Za-z_][A-Za-z0-9_]*[ \t]+as[ \t]+(integer)\b")
_FOREIGN_WITH_ARGUMENTS = re.compile(r"\bwith (arguments)\b")
_FOREIGN_ARGUMENTS_REF = re.compile(r"\bwith arguments\s+([a-z_][a-z0-9_]*)\b")

# Canonical invocation suffix order from src/diagnostics.rs (`parse.suffix_order`).
_SUFFIX_ORDER: tuple[str, ...] = (
    "discard stderr",
    "timeout",
    "keep status as",
    "keep result as",
    "keep secret",
    "cache",
    "retry",
)


def _suffix_rank(clause: str) -> int:
    for idx, prefix in enumerate(_SUFFIX_ORDER):
        if clause == prefix or clause.startswith(prefix + " "):
            return idx
    return -1


def _typo_word(word: str) -> str:
    """Introduces a deterministic single typo guaranteed to differ from `word`."""
    if len(word) >= 2:
        for i in range(len(word) - 1):
            if word[i] != word[i + 1]:
                chars = list(word)
                chars[i], chars[i + 1] = chars[i + 1], chars[i]
                return "".join(chars)
    return word + "x"


def _previous_line_is_code(text: str, newline_pos: int) -> bool:
    prev_start = text.rfind("\n", 0, newline_pos) + 1
    prev_line = text[prev_start:newline_pos].strip()
    return bool(prev_line) and not prev_line.startswith("#")


def _find_drop_save_to(text: str) -> list[tuple[int, int, int]]:
    sites = []
    for match in _DROP_SAVE_TO.finditer(text):
        window_start = match.start() + len("then ")
        cut_start = match.start() + len("then save ")
        cut_end = match.end()  # removes "to " including the space
        sites.append((window_start, cut_start, cut_end))
    return sites


def _find_drop_append_to(text: str) -> list[tuple[int, int, int]]:
    sites = []
    for match in _DROP_APPEND_TO.finditer(text):
        window_start = match.start() + len("then ")
        cut_start = match.start() + len("then append ")
        cut_end = match.end()
        sites.append((window_start, cut_start, cut_end))
    return sites


def _find_typo_applet(text: str) -> list[EditSite]:
    sites = []
    for match in _APPLET_CALL.finditer(text):
        action = match.group(2)
        start, end = match.span(2)
        replacement = _typo_word(action)
        sites.append(
            EditSite(
                window_start=match.start(1),
                edit_start=start,
                edit_end=end,
                replacement=replacement,
                highlight_len=len(replacement),
            )
        )
    return sites


def _find_typo_parameter(text: str) -> list[EditSite]:
    sites = []
    for match in _PARAM_CALL.finditer(text):
        param = match.group(1)
        start, end = match.span(1)
        replacement = _typo_word(param)
        sites.append(
            EditSite(
                window_start=start,
                edit_start=start,
                edit_end=end,
                replacement=replacement,
                highlight_len=len(replacement),
            )
        )
    return sites


def _find_wrong_suffix_order(text: str) -> list[EditSite]:
    sites = []
    for match in _TWO_SUFFIXES.finditer(text):
        first, second = match.group(1), match.group(2)
        rank_a, rank_b = _suffix_rank(first), _suffix_rank(second)
        if rank_a >= 0 and rank_b >= 0 and rank_a < rank_b:
            replacement = f"and {second} and {first}"
            sites.append(
                EditSite(
                    window_start=match.start(),
                    edit_start=match.start(),
                    edit_end=match.end(),
                    replacement=replacement,
                    highlight_len=len(replacement),
                )
            )
    return sites


def _group_replacer(pattern: re.Pattern[str], group: int, replacement: str) -> Callable[[str], list[EditSite]]:
    def finder(text: str) -> list[EditSite]:
        sites = []
        for match in pattern.finditer(text):
            start, end = match.span(group)
            sites.append(
                EditSite(
                    window_start=start,
                    edit_start=start,
                    edit_end=end,
                    replacement=replacement,
                    highlight_len=len(replacement),
                )
            )
        return sites

    return finder


def _find_foreign_assignment(keyword: str) -> Callable[[str], list[EditSite]]:
    def finder(text: str) -> list[EditSite]:
        sites = []
        for match in _FOREIGN_ASSIGNMENT.finditer(text):
            indent, expr, name = match.group(1), match.group(2), match.group(3)
            replacement = f"set {name} to {expr}" if keyword == "set" else f"let {name} = {expr}"
            start = match.start() + len(indent)
            sites.append(
                EditSite(
                    window_start=start,
                    edit_start=start,
                    edit_end=match.end(),
                    replacement=replacement,
                    highlight_len=len(replacement),
                )
            )
        return sites

    return finder


def _find_inline_redirect(pattern: re.Pattern[str], operator: str) -> Callable[[str], list[EditSite]]:
    def finder(text: str) -> list[EditSite]:
        sites = []
        for match in pattern.finditer(text):
            if not _previous_line_is_code(text, match.start()):
                continue
            target = match.group(1)
            replacement = f" {operator} {target}"
            sites.append(
                EditSite(
                    window_start=match.start() + 1,
                    edit_start=match.start(),
                    edit_end=match.end(),
                    replacement=replacement,
                    highlight_len=len(replacement) - 1,
                )
            )
        return sites

    return finder


def _find_foreign_arguments_ref(alias: str) -> Callable[[str], list[EditSite]]:
    def finder(text: str) -> list[EditSite]:
        sites = []
        for match in _FOREIGN_ARGUMENTS_REF.finditer(text):
            if match.group(1) == alias:
                continue
            start, end = match.span(1)
            sites.append(
                EditSite(
                    window_start=start,
                    edit_start=start,
                    edit_end=end,
                    replacement=alias,
                    highlight_len=len(alias),
                )
            )
        return sites

    return finder


def _find_foreign_stderr_file(text: str) -> list[EditSite]:
    sites = []
    for match in _FOREIGN_STDERR_FILE.finditer(text):
        replacement = f"2>{match.group(1)}"
        sites.append(
            EditSite(
                window_start=match.start(),
                edit_start=match.start(),
                edit_end=match.end(),
                replacement=replacement,
                highlight_len=len(replacement),
            )
        )
    return sites


def _no_deletions(_text: str) -> list[tuple[int, int, int]]:
    return []


TAXONOMY: dict[str, Mutation] = {
    "drop_save_to": Mutation(
        kind="drop_save_to",
        description='drop the `to` in `then save to "PATH"`',
        find=_find_drop_save_to,
        code="parse.foreign.save_missing_to",
    ),
    "drop_append_to": Mutation(
        kind="drop_append_to",
        description='drop the `to` in `then append to "PATH"`',
        find=_find_drop_append_to,
        code="parse.foreign.save_missing_to",
    ),
    "typo_applet": Mutation(
        kind="typo_applet",
        description="introduce a typo in an applet action name",
        find=_no_deletions,
        code="applet.unknown",
        find_edits=_find_typo_applet,
    ),
    "typo_parameter": Mutation(
        kind="typo_parameter",
        description="introduce a typo in an invocation parameter name",
        find=_no_deletions,
        code="applet.parameter.unknown",
        find_edits=_find_typo_parameter,
    ),
    "wrong_suffix_order": Mutation(
        kind="wrong_suffix_order",
        description="swap two canonical invocation suffixes out of order",
        find=_no_deletions,
        code="parse.suffix_order",
        find_edits=_find_wrong_suffix_order,
    ),
    "foreign_elif": Mutation(
        kind="foreign_elif",
        description="replace `otherwise if` with foreign `elif`",
        find=_no_deletions,
        code="parse.foreign.elif",
        find_edits=_group_replacer(_FOREIGN_ELIF, 1, "elif"),
    ),
    "foreign_else": Mutation(
        kind="foreign_else",
        description="replace `otherwise` with foreign `else`",
        find=_no_deletions,
        code="parse.foreign.else",
        find_edits=_group_replacer(_FOREIGN_ELSE, 1, "else"),
    ),
    "foreign_for_in": Mutation(
        kind="foreign_for_in",
        description="replace `for each X in` with foreign `for X in`",
        find=_no_deletions,
        code="parse.foreign.for_in",
        find_edits=_group_replacer(_FOREIGN_FOR_IN, 1, "for"),
    ),
    "foreign_assignment_set": Mutation(
        kind="foreign_assignment_set",
        description="replace `use value EXPR as NAME` with foreign `set NAME to EXPR`",
        find=_no_deletions,
        code="parse.foreign.assignment",
        find_edits=_find_foreign_assignment("set"),
    ),
    "foreign_assignment_let": Mutation(
        kind="foreign_assignment_let",
        description="replace `use value EXPR as NAME` with foreign `let NAME = EXPR`",
        find=_no_deletions,
        code="parse.foreign.assignment",
        find_edits=_find_foreign_assignment("let"),
    ),
    "foreign_redirect_stdout_save": Mutation(
        kind="foreign_redirect_stdout_save",
        description='replace `then save to "PATH"` with shell `> "PATH"`',
        find=_no_deletions,
        code="parse.foreign.redirect_stdout",
        find_edits=_find_inline_redirect(_FOREIGN_REDIRECT_SAVE, ">"),
    ),
    "foreign_redirect_stdout_append": Mutation(
        kind="foreign_redirect_stdout_append",
        description='replace `then append to "PATH"` with shell `>> "PATH"`',
        find=_no_deletions,
        code="parse.foreign.redirect_stdout",
        find_edits=_find_inline_redirect(_FOREIGN_REDIRECT_APPEND, ">>"),
    ),
    "foreign_redirect_stderr_discard": Mutation(
        kind="foreign_redirect_stderr_discard",
        description="replace `and discard stderr` with shell `2>/dev/null`",
        find=_no_deletions,
        code="parse.foreign.discard_stderr",
        find_edits=_group_replacer(_FOREIGN_DISCARD_STDERR, 0, "2>/dev/null"),
    ),
    "foreign_redirect_stderr_file": Mutation(
        kind="foreign_redirect_stderr_file",
        description='replace `and stderr to "PATH"` with shell `2>"PATH"`',
        find=_no_deletions,
        code="parse.foreign.redirect_stderr",
        find_edits=_find_foreign_stderr_file,
    ),
    "foreign_pipe": Mutation(
        kind="foreign_pipe",
        description='replace `pipe to "CMD"` with shell `| "CMD"`',
        find=_no_deletions,
        code="parse.foreign.pipe",
        find_edits=_find_inline_redirect(_FOREIGN_PIPE, "|"),
    ),
    "foreign_type_alias_string": Mutation(
        kind="foreign_type_alias_string",
        description="replace `accept NAME as text` with foreign `string`",
        find=_no_deletions,
        code="parse.foreign.type_alias",
        find_edits=_group_replacer(_FOREIGN_TYPE_TEXT, 1, "string"),
    ),
    "foreign_type_alias_int": Mutation(
        kind="foreign_type_alias_int",
        description="replace `accept NAME as integer` with foreign `int`",
        find=_no_deletions,
        code="parse.foreign.type_alias",
        find_edits=_group_replacer(_FOREIGN_TYPE_INT, 1, "int"),
    ),
    "foreign_arguments_param_args": Mutation(
        kind="foreign_arguments_param_args",
        description="replace `with arguments` with foreign `with args`",
        find=_no_deletions,
        code="check.parameter.direct",
        find_edits=_group_replacer(_FOREIGN_WITH_ARGUMENTS, 1, "args"),
    ),
    "foreign_arguments_param_argv": Mutation(
        kind="foreign_arguments_param_argv",
        description="replace `with arguments` with foreign `with argv`",
        find=_no_deletions,
        code="check.parameter.direct",
        find_edits=_group_replacer(_FOREIGN_WITH_ARGUMENTS, 1, "argv"),
    ),
    "foreign_arguments_ref_args": Mutation(
        kind="foreign_arguments_ref_args",
        description="replace `with arguments NAME` with undeclared foreign `args`",
        find=_no_deletions,
        code="parse.foreign.arguments",
        find_edits=_find_foreign_arguments_ref("args"),
    ),
    "foreign_arguments_ref_argv": Mutation(
        kind="foreign_arguments_ref_argv",
        description="replace `with arguments NAME` with undeclared foreign `argv`",
        find=_no_deletions,
        code="parse.foreign.arguments",
        find_edits=_find_foreign_arguments_ref("argv"),
    ),
}


def apply_sites(text: str, sites: list[tuple[int, int, int]]) -> tuple[str, list[tuple[int, int]]]:
    """Applies the chosen deletion sites and returns the new text and each site's window in it.

    Sites are applied in ascending order; `removed` tracks how much text earlier cuts
    took out, so later offsets map into the new text.
    """
    pieces: list[str] = []
    windows: list[tuple[int, int]] = []
    cursor = 0
    removed = 0
    for window_start, cut_start, cut_end in sorted(sites, key=lambda s: s[1]):
        pieces.append(text[cursor:cut_start])
        windows.append((window_start - removed, cut_start - removed + 1))
        cursor = cut_end
        removed += cut_end - cut_start
    pieces.append(text[cursor:])
    return "".join(pieces), windows


def apply_edit_sites(text: str, sites: list[EditSite]) -> tuple[str, list[tuple[int, int]]]:
    """Applies non-overlapping EditSite edits and returns (new_text, windows)."""
    pieces: list[str] = []
    windows: list[tuple[int, int]] = []
    cursor = 0
    delta = 0
    for site in sorted(sites, key=lambda s: (s.edit_start, s.edit_end)):
        pieces.append(text[cursor:site.edit_start])
        pieces.append(site.replacement)
        win_start = site.window_start + delta
        if site.highlight_len is not None:
            win_end = win_start + max(1, site.highlight_len)
        elif site.replacement:
            win_end = win_start + max(1, len(site.replacement))
        else:
            win_end = site.edit_start + delta + 1
        windows.append((win_start, win_end))
        cursor = site.edit_end
        delta += len(site.replacement) - (site.edit_end - site.edit_start)
    pieces.append(text[cursor:])
    return "".join(pieces), windows


def _mutation_sites(mutation: Mutation, text: str) -> list[EditSite]:
    if mutation.find_edits is not None:
        return mutation.find_edits(text)
    return [
        EditSite(window_start=w, edit_start=s, edit_end=e)
        for w, s, e in mutation.find(text)
    ]


def _pick_non_overlapping(
    candidates: list[tuple[str, EditSite]],
    rng: random.Random,
    target_count: int,
) -> list[tuple[str, EditSite]]:
    pool = list(candidates)
    rng.shuffle(pool)
    chosen: list[tuple[str, EditSite]] = []
    for kind, site in pool:
        if any(site.edit_start < other.edit_end and other.edit_start < site.edit_end for _, other in chosen):
            continue
        chosen.append((kind, site))
        if len(chosen) >= target_count:
            break
    chosen.sort(key=lambda item: (item[1].edit_start, item[1].edit_end))
    return chosen


def choose_mutations(
    text: str, rng: random.Random, max_mutations: int, kinds: list[str]
) -> tuple[str, list[tuple[str, int, int]], list[tuple[int, int]]]:
    """Picks 1..max_mutations sites over the taxonomy kinds, applies them, and returns
    (mutated text, [(kind, window_start, window_end)] in character offsets, windows)."""
    uses_replacements = any(TAXONOMY[kind].find_edits is not None for kind in kinds)
    if not uses_replacements:
        legacy_candidates: list[tuple[str, tuple[int, int, int]]] = []
        for kind in kinds:
            for site in TAXONOMY[kind].find(text):
                legacy_candidates.append((kind, site))
        if not legacy_candidates:
            return text, [], []
        count = min(rng.randint(1, max_mutations), len(legacy_candidates))
        chosen_legacy = rng.sample(legacy_candidates, count)
        mutated, windows = apply_sites(text, [site for _, site in chosen_legacy])
        labelled = [
            (kind, w[0], w[1])
            for (kind, _), w in zip(sorted(chosen_legacy, key=lambda c: c[1][1]), windows)
        ]
        return mutated, labelled, windows

    candidates: list[tuple[str, EditSite]] = []
    for kind in kinds:
        for site in _mutation_sites(TAXONOMY[kind], text):
            candidates.append((kind, site))
    if not candidates:
        return text, [], []
    count = min(rng.randint(1, max_mutations), len(candidates))
    chosen = _pick_non_overlapping(candidates, rng, count)
    mutated, windows = apply_edit_sites(text, [site for _, site in chosen])
    labelled = [(kind, w[0], w[1]) for (kind, _), w in zip(chosen, windows)]
    return mutated, labelled, windows


def byte_window(text: str, window: tuple[int, int]) -> tuple[int, int]:
    start, end = window
    return len(text[:start].encode("utf-8")), len(text[:end].encode("utf-8"))


def span_bytes(diagnostic: dict) -> tuple[int, int] | None:
    span = diagnostic.get("span")
    if not isinstance(span, dict):
        return None
    start = span.get("start_byte")
    end = span.get("end_byte")
    if not isinstance(start, int) or not isinstance(end, int):
        return None
    return start, max(end, start + 1)


def localised(diagnostics: list[dict], mutated: str, windows: list[tuple[int, int]]) -> bool:
    """True when the first diagnostic's span overlaps a mutated window."""
    if not diagnostics or not windows:
        return False
    first = span_bytes(diagnostics[0])
    if first is None:
        return False
    for window in windows:
        w_start, w_end = byte_window(mutated, window)
        if first[0] < w_end and w_start < first[1]:
            return True
    return False


def is_specific(diagnostics: list[dict]) -> bool:
    return bool(diagnostics) and diagnostics[0].get("code") not in GENERIC_CODES


def has_proposed_fix(diagnostics: list[dict]) -> bool:
    """True when at least one diagnostic carries a non-empty `fixes` array."""
    for diagnostic in diagnostics:
        fixes = diagnostic.get("fixes")
        if isinstance(fixes, list) and any(isinstance(fix, dict) for fix in fixes):
            return True
    return False


def _parse_check_output(proc: subprocess.CompletedProcess[str]) -> tuple[bool, list[dict]]:
    try:
        report = json.loads(proc.stdout)
    except (json.JSONDecodeError, TypeError):
        report = None
    if not isinstance(report, dict):
        return True, [{"severity": "error", "code": "check_failed", "message": "unreadable check output"}]
    diagnostics = [d for d in report.get("diagnostics", []) if isinstance(d, dict)]
    failed = proc.returncode != 0 or any(d.get("severity") == "error" for d in diagnostics)
    return failed, diagnostics


def run_check(execute: str, path: Path, timeout: int) -> tuple[bool, list[dict]]:
    """Runs `execute check --json` and returns (failed, diagnostics)."""
    try:
        proc = subprocess.run(
            [execute, "check", "--json", str(path)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return True, [{"severity": "error", "code": "check_failed", "message": "check timed out"}]
    return _parse_check_output(proc)


def run_check_fix(execute: str, path: Path, timeout: int) -> tuple[bool, list[dict], int, str]:
    """Runs `execute check --fix --json` on a copy of `path`.

    Returns (post_failed, post_diagnostics, applied_count, post_text).
    """
    with tempfile.TemporaryDirectory(prefix="repair-bench-fix-") as scratch:
        fix_target = Path(scratch) / path.name
        shutil.copyfile(path, fix_target)
        try:
            proc = subprocess.run(
                [execute, "check", "--fix", "--json", str(fix_target)],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=timeout,
            )
        except subprocess.TimeoutExpired:
            return (
                True,
                [{"severity": "error", "code": "check_failed", "message": "check --fix timed out"}],
                0,
                fix_target.read_text(encoding="utf-8", errors="replace"),
            )
        match = _APPLIED_FIXES_RE.search(proc.stderr or "")
        applied_count = int(match.group(1)) if match else 0
        post_failed, post_diagnostics = _parse_check_output(proc)
        post_text = fix_target.read_text(encoding="utf-8", errors="replace")
        return post_failed, post_diagnostics, applied_count, post_text


def corpus_files(corpus: Path) -> list[Path]:
    return sorted(p for p in corpus.rglob("*.program") if p.is_file())


def relative(path: Path) -> str:
    try:
        return path.resolve().relative_to(ROOT).as_posix()
    except ValueError:
        return path.as_posix()


def _expected_codes_for_labels(labels: list[tuple[str, int, int]]) -> list[str]:
    codes: list[str] = []
    seen: set[str] = set()
    for kind, _, _ in labels:
        code = TAXONOMY[kind].code if kind in TAXONOMY else kind
        if code and code not in seen:
            seen.add(code)
            codes.append(code)
    return codes


def _evaluate_case(
    *,
    program: str,
    source: str,
    target: Path,
    mutated: str,
    labels: list[tuple[str, int, int]],
    windows: list[tuple[int, int]],
    expected_codes: list[str],
    timeout: int,
    checker: CheckerFn,
    fixer: FixerFn | None,
    dry_run: bool,
    fixable_expected: bool | None = None,
    expected_fix: str | None = None,
) -> dict:
    case: dict = {
        "program": program,
        "source": source,
        "mutations": [
            {
                "kind": k,
                "code": TAXONOMY[k].code if k in TAXONOMY else (expected_codes[0] if expected_codes else k),
                "window": [s, e],
            }
            for k, s, e in labels
        ],
        "expected_codes": expected_codes,
        "detected": False,
        "localised": False,
        "specific": False,
        "fix_proposed": False,
        "fixes_applied": 0,
        "repaired_clean": False,
        "first_code": None,
        "post_first_code": None,
        "diagnostics": 0,
        "post_diagnostics": 0,
    }
    if fixable_expected is not None:
        case["fixable_expected"] = fixable_expected
    if dry_run:
        return case

    failed, diagnostics = checker(target, timeout)
    proposed = has_proposed_fix(diagnostics)
    repaired_clean = False
    fixes_applied = 0
    post_diagnostics: list[dict] = []

    if failed and fixer is not None:
        post_failed, post_diagnostics, fixes_applied, post_text = fixer(target, timeout)
        if fixes_applied > 0:
            proposed = True
        repaired_clean = not post_failed
        if expected_fix is not None and post_text == expected_fix and not post_failed:
            case["matched_expected_fix"] = True
        elif expected_fix is not None:
            case["matched_expected_fix"] = post_text == expected_fix

    case.update(
        {
            "detected": failed,
            "localised": failed and localised(diagnostics, mutated, windows),
            "specific": failed and is_specific(diagnostics),
            "fix_proposed": failed and proposed,
            "fixes_applied": fixes_applied,
            "repaired_clean": failed and repaired_clean,
            "first_code": diagnostics[0].get("code") if diagnostics else None,
            "post_first_code": post_diagnostics[0].get("code") if post_diagnostics else None,
            "diagnostics": len(diagnostics),
            "post_diagnostics": len(post_diagnostics),
        }
    )
    return case


def run_benchmark(
    execute: str,
    corpus: Path,
    seed: int,
    max_mutations: int,
    timeout: int,
    kinds: list[str] | None = None,
    *,
    foreign_constructs_path: Path | None = None,
    include_catalog: bool = False,
    run_fix: bool = True,
    dry_run: bool = False,
    checker: CheckerFn | None = None,
    fixer: FixerFn | None = None,
) -> dict:
    kinds = kinds or sorted(TAXONOMY)
    unknown = [k for k in kinds if k not in TAXONOMY]
    if unknown:
        raise ValueError(f"unknown mutation kind(s): {', '.join(unknown)}")

    active_checker: CheckerFn = checker or (lambda p, t: run_check(execute, p, t))
    active_fixer: FixerFn | None = None
    if run_fix and not dry_run:
        active_fixer = fixer or (lambda p, t: run_check_fix(execute, p, t))

    constructs: list[ForeignConstruct] = []
    if include_catalog:
        catalog_path = foreign_constructs_path or DEFAULT_FOREIGN_CONSTRUCTS
        constructs = load_foreign_constructs(catalog_path)

    rng = random.Random(seed)
    cases: list[dict] = []
    clean = 0
    skipped = 0
    catalog_count = 0

    with tempfile.TemporaryDirectory(prefix="repair-bench-") as scratch:
        scratch_dir = Path(scratch)
        for index, path in enumerate(corpus_files(corpus)):
            if not dry_run:
                original_failed, _ = active_checker(path, timeout)
                if original_failed:
                    skipped += 1
                    continue
            clean += 1
            text = path.read_text(encoding="utf-8")
            mutated, labels, windows = choose_mutations(text, rng, max_mutations, kinds)
            if not labels:
                continue
            target = scratch_dir / f"{index}-{path.name}"
            target.write_text(mutated, encoding="utf-8", newline="\n")
            cases.append(
                _evaluate_case(
                    program=relative(path),
                    source="corpus",
                    target=target,
                    mutated=mutated,
                    labels=labels,
                    windows=windows,
                    expected_codes=_expected_codes_for_labels(labels),
                    timeout=timeout,
                    checker=active_checker,
                    fixer=active_fixer,
                    dry_run=dry_run,
                )
            )

        for index, entry in enumerate(constructs):
            catalog_count += 1
            target = scratch_dir / f"catalog-{index}-{entry.id}.program"
            target.write_text(entry.example, encoding="utf-8", newline="\n")
            window = (0, max(1, len(entry.example.rstrip("\n"))))
            cases.append(
                _evaluate_case(
                    program=f"foreign_constructs:{entry.id}",
                    source="foreign_constructs",
                    target=target,
                    mutated=entry.example,
                    labels=[(f"foreign_construct:{entry.id}", window[0], window[1])],
                    windows=[window],
                    expected_codes=[entry.code],
                    timeout=timeout,
                    checker=active_checker,
                    fixer=active_fixer,
                    dry_run=dry_run,
                    fixable_expected=entry.fixable,
                    expected_fix=entry.expected_fix,
                )
            )

    return build_report(
        execute,
        seed,
        max_mutations,
        kinds,
        clean,
        skipped,
        cases,
        dry_run=dry_run,
        catalog_cases=catalog_count,
    )


def ratio(numerator: int, denominator: int) -> float:
    return round(numerator / denominator, 4) if denominator else 0.0


def _case_codes(case: dict) -> list[str]:
    expected = case.get("expected_codes")
    if isinstance(expected, list) and expected:
        return [str(code) for code in expected if code]
    codes: list[str] = []
    seen: set[str] = set()
    for mutation in case.get("mutations", []):
        if not isinstance(mutation, dict):
            continue
        code = mutation.get("code")
        if not code:
            kind = mutation.get("kind", "")
            code = TAXONOMY[kind].code if kind in TAXONOMY else (kind or "unknown")
        if code not in seen:
            seen.add(code)
            codes.append(str(code))
    if codes:
        return codes
    first = case.get("first_code")
    return [str(first)] if first else ["unknown"]


def build_category_breakdown(cases: list[dict]) -> list[dict]:
    """Computes per-category repair metrics grouped by expected diagnostic code."""
    buckets: dict[str, dict[str, int]] = {}
    for case in cases:
        for code in _case_codes(case):
            bucket = buckets.setdefault(
                code,
                {"mutated": 0, "detected": 0, "fix_proposed": 0, "repaired_clean": 0},
            )
            bucket["mutated"] += 1
            if case.get("detected"):
                bucket["detected"] += 1
            if case.get("fix_proposed"):
                bucket["fix_proposed"] += 1
            if case.get("repaired_clean"):
                bucket["repaired_clean"] += 1
    breakdown: list[dict] = []
    for code in sorted(buckets):
        b = buckets[code]
        breakdown.append(
            {
                "code": code,
                "mutated": b["mutated"],
                "detected": b["detected"],
                "fix_proposed": b["fix_proposed"],
                "repaired_clean": b["repaired_clean"],
                "detection_rate": ratio(b["detected"], b["mutated"]),
                "repair_rate": ratio(b["repaired_clean"], b["mutated"]),
            }
        )
    return breakdown


def build_report(
    execute: str,
    seed: int,
    max_mutations: int,
    kinds: list[str],
    clean: int,
    skipped: int,
    cases: list[dict],
    *,
    dry_run: bool = False,
    catalog_cases: int = 0,
) -> dict:
    mutated = len(cases)
    detected = sum(1 for c in cases if c.get("detected"))
    localised_count = sum(1 for c in cases if c.get("localised"))
    specific = sum(1 for c in cases if c.get("specific"))
    fix_proposed = sum(1 for c in cases if c.get("fix_proposed"))
    repaired_clean = sum(1 for c in cases if c.get("repaired_clean"))
    diagnostics = sum(c.get("diagnostics", 0) for c in cases)
    mutations = sum(len(c.get("mutations", [])) for c in cases)
    metrics = {
        "detection_rate": ratio(detected, mutated),
        "localisation_rate": ratio(localised_count, mutated),
        "specificity_rate": ratio(specific, detected),
        "fix_proposed_rate": ratio(fix_proposed, detected),
        "repair_rate": ratio(repaired_clean, mutated),
        "diagnostics_per_mutation": round(diagnostics / mutations, 4) if mutations else 0.0,
    }
    return {
        "protocol": PROTOCOL,
        "schema": SCHEMA,
        "taxonomy_version": TAXONOMY_VERSION,
        "seed": seed,
        "max_mutations": max_mutations,
        "kinds": kinds,
        "dry_run": dry_run,
        "corpus": {
            "clean": clean,
            "skipped_not_clean": skipped,
            "mutated_programs": mutated,
            "catalog_cases": catalog_cases,
        },
        "mutations": mutations,
        "metrics": metrics,
        "categories": build_category_breakdown(cases),
        "cases": cases,
    }


def compare_to_baseline(metrics: dict, baseline: dict) -> list[str]:
    """Returns one message per metric that is worse than the baseline."""
    problems = []
    base_metrics = baseline.get("metrics", {})
    for name in HIGHER_IS_BETTER:
        if name in base_metrics and metrics.get(name, 0.0) < base_metrics[name] - 1e-9:
            problems.append(f"{name} dropped: {metrics.get(name, 0.0)} < baseline {base_metrics[name]}")
    for name in LOWER_IS_BETTER:
        if name in base_metrics and metrics.get(name, 0.0) > base_metrics[name] + 1e-9:
            problems.append(f"{name} rose: {metrics.get(name, 0.0)} > baseline {base_metrics[name]}")
    return problems


def check_thresholds(
    metrics: dict,
    *,
    min_repair_rate: float | None = None,
    min_detection_rate: float | None = None,
) -> list[str]:
    """Returns one message per configured ratchet threshold that was missed."""
    problems: list[str] = []
    if min_detection_rate is not None:
        actual = float(metrics.get("detection_rate", 0.0))
        if actual < min_detection_rate - 1e-9:
            problems.append(f"detection_rate below threshold: {actual} < {min_detection_rate}")
    if min_repair_rate is not None:
        actual = float(metrics.get("repair_rate", 0.0))
        if actual < min_repair_rate - 1e-9:
            problems.append(f"repair_rate below threshold: {actual} < {min_repair_rate}")
    return problems


def summary_lines(report: dict) -> list[str]:
    corpus = report["corpus"]
    mode = " [dry-run]" if report.get("dry_run") else ""
    lines = [
        f"protocol: {report.get('protocol', PROTOCOL)}{mode}",
        f"corpus: {corpus['clean']} clean programs, {corpus['skipped_not_clean']} skipped, "
        f"{corpus['mutated_programs']} mutated ({corpus.get('catalog_cases', 0)} catalog), "
        f"{report['mutations']} mutations (seed {report['seed']})",
    ]
    for name, value in report["metrics"].items():
        lines.append(f"  {name:<26} {value}")
    categories = report.get("categories", [])
    if categories:
        lines.append("categories:")
        lines.append(
            f"  {'code':<34} {'mut':>4} {'det':>4} {'fix':>4} {'rep':>4} {'rate':>7}"
        )
        for cat in categories:
            lines.append(
                f"  {cat['code']:<34} {cat['mutated']:>4} {cat['detected']:>4} "
                f"{cat['fix_proposed']:>4} {cat['repaired_clean']:>4} {cat['repair_rate']:>7.4f}"
            )
    return lines


def render_markdown(report: dict) -> str:
    """Renders a GitHub-flavored Markdown summary of the repair benchmark report."""
    corpus = report["corpus"]
    mode = " (dry run)" if report.get("dry_run") else ""
    lines = [
        f"# Repair Benchmark Report{mode}",
        "",
        f"- **Protocol:** `{report.get('protocol', PROTOCOL)}`",
        f"- **Seed:** `{report['seed']}` (taxonomy v{report.get('taxonomy_version', TAXONOMY_VERSION)})",
        f"- **Corpus:** {corpus['clean']} clean, {corpus['skipped_not_clean']} skipped, "
        f"{corpus['mutated_programs']} evaluated ({corpus.get('catalog_cases', 0)} catalog), "
        f"{report['mutations']} mutations",
        "",
        "## Metrics",
        "",
        "| Metric | Value |",
        "| --- | ---: |",
    ]
    for name, value in report["metrics"].items():
        lines.append(f"| `{name}` | {value:.4f} |")

    categories = report.get("categories", [])
    if categories:
        lines.extend(
            [
                "",
                "## Per-Category Breakdown",
                "",
                "| Code | Mutated | Detected | Fix Proposed | Repaired Clean | Repair Rate |",
                "| --- | ---: | ---: | ---: | ---: | ---: |",
            ]
        )
        for cat in categories:
            lines.append(
                f"| `{cat['code']}` | {cat['mutated']} | {cat['detected']} | "
                f"{cat['fix_proposed']} | {cat['repaired_clean']} | {cat['repair_rate']:.4f} |"
            )
    return "\n".join(lines) + "\n"


def _validate_rate(name: str, value: float | None) -> str | None:
    if value is not None and not (0.0 <= value <= 1.0):
        return f"repair_bench: {name} must be between 0.0 and 1.0"
    return None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--execute", help="path to the execute binary (required unless --dry-run)")
    parser.add_argument("--corpus", type=Path, default=DEFAULT_CORPUS)
    parser.add_argument(
        "--foreign-constructs",
        type=Path,
        default=DEFAULT_FOREIGN_CONSTRUCTS,
        help="path to foreign_constructs.json catalog",
    )
    parser.add_argument(
        "--include-catalog",
        action="store_true",
        help="also evaluate every entry in foreign_constructs.json",
    )
    parser.add_argument(
        "--kinds",
        help="comma-separated list of taxonomy mutation kinds to apply",
    )
    parser.add_argument("--seed", type=int, default=DEFAULT_SEED)
    parser.add_argument("--max-mutations", type=int, default=DEFAULT_MAX_MUTATIONS)
    parser.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT)
    parser.add_argument("--no-fix", action="store_true", help="skip running check --fix")
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="generate deterministic mutations without running execute",
    )
    parser.add_argument(
        "--min-repair-rate",
        type=float,
        help="fail with exit 1 if overall repair_rate is below this value (0.0..1.0)",
    )
    parser.add_argument(
        "--min-detection-rate",
        type=float,
        help="fail with exit 1 if overall detection_rate is below this value (0.0..1.0)",
    )
    parser.add_argument(
        "--format",
        choices=("text", "json", "markdown"),
        default="text",
        help="stdout summary format",
    )
    parser.add_argument("--report", type=Path, help="write the full JSON report here")
    parser.add_argument("--markdown", type=Path, help="write the Markdown summary here")
    parser.add_argument("--baseline", type=Path, help="fail when a metric is worse than this file")
    parser.add_argument("--write-baseline", type=Path, help="write the metrics as a baseline")
    args = parser.parse_args(argv)

    if args.max_mutations < 1:
        print("repair_bench: --max-mutations must be at least 1", file=sys.stderr)
        return 2
    for flag_name, flag_val in (
        ("--min-repair-rate", args.min_repair_rate),
        ("--min-detection-rate", args.min_detection_rate),
    ):
        err = _validate_rate(flag_name, flag_val)
        if err:
            print(err, file=sys.stderr)
            return 2

    execute = args.execute or "dry-run"
    if not args.dry_run:
        if not args.execute:
            print("repair_bench: --execute is required unless --dry-run is set", file=sys.stderr)
            return 2
        if shutil.which(args.execute) is None and not Path(args.execute).is_file():
            print(f"repair_bench: execute binary not found: {args.execute}", file=sys.stderr)
            return 2
    if not args.corpus.is_dir():
        print(f"repair_bench: corpus folder not found: {args.corpus}", file=sys.stderr)
        return 2

    kinds: list[str] | None = None
    if args.kinds is not None:
        kinds = [k.strip() for k in args.kinds.split(",") if k.strip()]
        if not kinds:
            print("repair_bench: --kinds must name at least one mutation kind", file=sys.stderr)
            return 2
        unknown = [k for k in kinds if k not in TAXONOMY]
        if unknown:
            print(f"repair_bench: unknown mutation kind(s): {', '.join(unknown)}", file=sys.stderr)
            return 2

    baseline = None
    if args.baseline is not None:
        try:
            baseline = json.loads(args.baseline.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            print(f"repair_bench: cannot read baseline {args.baseline}: {error}", file=sys.stderr)
            return 2

    try:
        report = run_benchmark(
            execute,
            args.corpus,
            args.seed,
            args.max_mutations,
            args.timeout,
            kinds=kinds,
            foreign_constructs_path=args.foreign_constructs,
            include_catalog=args.include_catalog,
            run_fix=not args.no_fix,
            dry_run=args.dry_run,
        )
    except (OSError, json.JSONDecodeError, ValueError) as error:
        print(f"repair_bench: {error}", file=sys.stderr)
        return 2

    markdown = render_markdown(report)
    if args.format == "json":
        print(json.dumps(report, indent=2))
    elif args.format == "markdown":
        print(markdown, end="")
    else:
        for line in summary_lines(report):
            print(line)

    if args.report is not None:
        args.report.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.markdown is not None:
        args.markdown.write_text(markdown, encoding="utf-8")
    if args.write_baseline is not None:
        baseline_out = {
            "protocol": PROTOCOL,
            "schema": SCHEMA,
            "taxonomy_version": TAXONOMY_VERSION,
            "seed": args.seed,
            "metrics": report["metrics"],
        }
        args.write_baseline.write_text(json.dumps(baseline_out, indent=2) + "\n", encoding="utf-8")

    if args.dry_run:
        return 0

    problems: list[str] = []
    if baseline is not None:
        problems.extend(compare_to_baseline(report["metrics"], baseline))
    problems.extend(
        check_thresholds(
            report["metrics"],
            min_repair_rate=args.min_repair_rate,
            min_detection_rate=args.min_detection_rate,
        )
    )
    for problem in problems:
        print(f"repair_bench: REGRESSION {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
