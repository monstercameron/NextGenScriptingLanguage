#!/usr/bin/env python3
"""Render docs/applets/ reference pages from all manifests/*.json.

Run with: python3 tools/applet_docs.py                (writes all pages and index)
          python3 tools/applet_docs.py --check        (exits 1 when any page is stale)
          python3 tools/applet_docs.py --per-applet   (explicitly include by-name/<applet>.md)
          python3 tools/applet_docs.py --no-per-applet (index + core.md + non-core.md only)

Standard library only. Reads every manifests/*.json deterministically and renders:
  - docs/applets/README.md           index of all applets grouped by namespace
  - docs/applets/core.md             all manifests/core.*.json applets
  - docs/applets/non-core.md         all non-core manifests/*.json applets
  - docs/applets/by-name/<name>.md   one standalone page per applet (enabled by default)

Each entry documents description, phrases, backend, lifecycle, stdin/cache/builtin
metadata, capabilities, declared effects, reversibility, parameters (types, required
flags, defaults, enum choices, constraints), parameter alternatives, outcomes, output
contract summary, and declared runnable examples.
"""
from __future__ import annotations

import argparse
import json
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MANIFEST_GLOB = "*.json"
CORE_MANIFEST_GLOB = "core.*.json"
OUT_DIR = Path("docs/applets")
BY_NAME_DIR = OUT_DIR / "by-name"
PAGE = OUT_DIR / "core.md"
NON_CORE_PAGE = OUT_DIR / "non-core.md"
INDEX_PAGE = OUT_DIR / "README.md"
TITLE = "Core applet reference"
NON_CORE_TITLE = "Non-core applet reference"
INDEX_TITLE = "Applet reference"


def load_manifest_entries(
    manifest_dir: Path,
    glob_pattern: str = MANIFEST_GLOB,
) -> list[tuple[str, dict]]:
    """Return (filename, manifest_dict) pairs sorted deterministically by applet name."""
    entries: list[tuple[str, dict]] = []
    for path in sorted(manifest_dir.glob(glob_pattern)):
        if not path.is_file():
            continue
        data = json.loads(path.read_text(encoding="utf-8"))
        entries.append((path.name, data))
    return sorted(entries, key=lambda item: (item[1]["name"], item[0]))


def load_manifests(
    manifest_dir: Path,
    glob_pattern: str = MANIFEST_GLOB,
) -> list[dict]:
    """Return applet manifests matching glob_pattern, sorted by applet name."""
    return [data for _, data in load_manifest_entries(manifest_dir, glob_pattern)]


def is_core_manifest(filename: str) -> bool:
    return filename.startswith("core.")


def namespace_of(name: str) -> str:
    """Return the top-level namespace for an applet name."""
    return name.split(".", 1)[0] if "." in name else "commands"


def cell(value) -> str:
    """Make one Markdown table cell: one line, pipes escaped."""
    return " ".join(str(value).split()).replace("|", "\\|")


def slug(heading: str) -> str:
    """GitHub-style anchor for a heading made of an applet name or namespace."""
    kept = "".join(ch for ch in heading.lower() if ch.isalnum() or ch in " -_")
    return kept.replace(" ", "-")


def format_value(value) -> str:
    """Format a JSON scalar/collection deterministically for Markdown."""
    if isinstance(value, str):
        return f"`{value}`"
    return f"`{json.dumps(value, sort_keys=True, ensure_ascii=False)}`"


def format_default(spec: dict) -> str:
    if "default" not in spec:
        return "—"
    return format_value(spec["default"])


def type_text(spec: dict) -> str:
    kind = str(spec.get("type", "any"))
    items = spec.get("items")
    if kind == "list" and items is not None:
        item = items if isinstance(items, str) else json.dumps(items, sort_keys=True)
        base = f"list of {item}"
    elif "enum" in spec:
        choices = ", ".join(f"`{value}`" for value in spec["enum"])
        base = f"{kind}, one of {choices}"
    else:
        base = kind

    constraints: list[str] = []
    if spec.get("nonempty") is True:
        constraints.append("non-empty")
    if "min_length" in spec:
        constraints.append(f"min length {spec['min_length']}")
    if "minimum" in spec and "maximum" in spec:
        constraints.append(f"{spec['minimum']}..{spec['maximum']}")
    elif "minimum" in spec:
        constraints.append(f">= {spec['minimum']}")
    elif "maximum" in spec:
        constraints.append(f"<= {spec['maximum']}")
    if "min_items" in spec:
        constraints.append(f"min {spec['min_items']} items")
    if "min_properties" in spec and "max_properties" in spec:
        constraints.append(f"{spec['min_properties']}..{spec['max_properties']} properties")
    elif "min_properties" in spec:
        constraints.append(f">= {spec['min_properties']} properties")
    elif "max_properties" in spec:
        constraints.append(f"<= {spec['max_properties']} properties")
    if "pattern" in spec:
        constraints.append(f"pattern `{spec['pattern']}`")

    if constraints:
        return f"{base} ({', '.join(constraints)})"
    return base


def reversibility_text(applet: dict) -> str:
    contract = applet.get("contract") or {}
    value = contract.get("reversibility")
    if value is None:
        value = applet.get("reversibility")
    if value is None:
        return "not declared"
    if isinstance(value, str):
        return f"`{value}`"
    return format_value(value)


def _output_summary(contract: dict) -> str | None:
    output = contract.get("output")
    parts: list[str] = []
    if isinstance(output, dict):
        otype = output.get("type")
        encoding = output.get("encoding")
        if otype:
            parts.append(f"`{otype}`")
        if encoding:
            parts.append(f"encoding `{encoding}`")
        fields = output.get("fields")
        if isinstance(fields, dict) and fields:
            parts.append(f"{len(fields)} fields")
    elif isinstance(output, str):
        parts.append(f"`{output}`")
    if contract.get("result_envelope") is True:
        parts.append("result envelope")
    return ", ".join(parts) if parts else None


def render_applet(
    applet: dict,
    *,
    heading_level: str = "###",
    manifest_file: str | None = None,
    per_applet_link: str | None = None,
    show_source_meta: bool = False,
) -> list[str]:
    contract = applet.get("contract") or {}
    name = applet["name"]
    heading = f"{heading_level} `{name}`"
    lines = [heading, "", cell(applet.get("description", "")), ""]

    if show_source_meta and manifest_file:
        group = "core" if is_core_manifest(manifest_file) else "non-core"
        lines += [
            f"- Manifest: `manifests/{manifest_file}` ({group}, namespace `{namespace_of(name)}`)",
        ]
    if per_applet_link:
        lines += [f"- Page: [{name}]({per_applet_link})"]

    phrases = applet.get("phrases", [])
    if phrases:
        if show_source_meta or per_applet_link:
            lines.append("")
        lines += ["Phrases: " + ", ".join(f'"{phrase}"' for phrase in phrases), ""]
    elif show_source_meta or per_applet_link:
        lines.append("")

    capabilities = contract.get("capabilities") or []
    effects = contract.get("effects") or []
    lifecycle = contract.get("lifecycle") or {}
    lifecycle_kind = lifecycle.get("kind", "unknown") if isinstance(lifecycle, dict) else str(lifecycle)
    backend = contract.get("backend", "unknown")

    meta_lines = [
        f"- Backend: `{backend}`, lifecycle `{lifecycle_kind}`",
        "- Capabilities: " + (", ".join(f"`{c}`" for c in capabilities) or "none declared"),
        "- Effects: " + (", ".join(f"`{e}`" for e in effects) or "none declared"),
        f"- Reversibility: {reversibility_text(applet)}",
    ]

    if "accepts_stdin" in applet:
        meta_lines.append(f"- Accepts stdin: {'yes' if applet['accepts_stdin'] else 'no'}")
    if "cacheable" in applet:
        meta_lines.append(f"- Cacheable: {'yes' if applet['cacheable'] else 'no'}")
    if applet.get("uncertain_on_failure") is True:
        meta_lines.append("- Uncertain on failure: yes")
    if "build_feature" in applet:
        meta_lines.append(f"- Build feature: `{applet['build_feature']}`")
    if "builtin" in applet:
        meta_lines.append(f"- Builtin: `{applet['builtin']}`")
    if isinstance(lifecycle, dict):
        if "timeout_ms" in lifecycle:
            meta_lines.append(f"- Lifecycle timeout: `{lifecycle['timeout_ms']} ms`")
        if "max_frame_bytes" in lifecycle:
            meta_lines.append(f"- Max frame bytes: `{lifecycle['max_frame_bytes']}`")
    output_summary = _output_summary(contract)
    if output_summary:
        meta_lines.append(f"- Output: {output_summary}")
    remote = contract.get("remote")
    if isinstance(remote, dict) and remote.get("endpoint"):
        meta_lines.append(f"- Remote endpoint: `{remote['endpoint']}`")

    lines += meta_lines + [""]

    parameters = applet.get("parameters") or {}
    if parameters:
        lines += [
            "| Parameter | Type | Required | Default | Description |",
            "| --- | --- | --- | --- | --- |",
        ]
        for pname, spec in parameters.items():
            required = "yes" if spec.get("required") is True else "no"
            default_val = format_default(spec)
            lines.append(
                f"| `{cell(pname)}` | {cell(type_text(spec))} | {required} "
                f"| {cell(default_val)} | {cell(spec.get('description', ''))} |"
            )
        lines.append("")
    else:
        lines += ["This applet takes no parameters.", ""]

    alternatives = applet.get("parameter_alternatives") or []
    if alternatives:
        lines.append("Parameter constraints:")
        lines.append("")
        for alt in alternatives:
            msg = alt.get("message") if isinstance(alt, dict) else str(alt)
            if msg:
                lines.append(f"- {cell(msg)}")
        lines.append("")

    outcomes = contract.get("outcomes") or []
    if outcomes:
        lines += ["| Outcome | Kind | Status |", "| --- | --- | --- |"]
        for outcome in outcomes:
            lines.append(
                f"| {cell(outcome.get('name', ''))} | {cell(outcome.get('kind', ''))} "
                f"| {cell(outcome.get('status', ''))} |"
            )
        lines.append("")

    examples = applet.get("examples") or []
    if not examples:
        lines += ["No example is declared in the manifest.", ""]
    for example in examples:
        lines += ["Example:", "", "```text", example.get("program", ""), "```", ""]
        if "expected_output" in example:
            expected = json.dumps(
                example["expected_output"],
                indent=2,
                sort_keys=True,
                ensure_ascii=False,
            )
            lines += ["Expected output:", "", "```json", expected, "```", ""]
    return lines


def render_page(
    applets: list[dict],
    *,
    title: str = TITLE,
    source_glob: str = CORE_MANIFEST_GLOB,
    group_label: str = "core",
    entries: list[tuple[str, dict]] | None = None,
    link_per_applet: bool = False,
) -> str:
    """Render a combined reference page for a list of applet manifests."""
    if entries is None:
        ordered = [(None, applet) for applet in sorted(applets, key=lambda a: a["name"])]
    else:
        ordered = sorted(entries, key=lambda item: (item[1]["name"], item[0] or ""))

    lines = [
        f"# {title}",
        "",
        f"<!-- Generated by tools/applet_docs.py from manifests/{source_glob}. "
        "Do not edit by hand: change the manifest and run python3 tools/applet_docs.py. -->",
        "",
        f"This page lists {len(ordered)} {group_label} applets, sorted by name. "
        "See the [applet reference index](README.md) for all namespaces.",
        "",
        "## Applets",
        "",
    ]
    if not ordered:
        lines += ["No applets are declared in this group.", ""]
        return "\n".join(lines).rstrip("\n") + "\n"

    for _, applet in ordered:
        name = applet["name"]
        entry_line = f"- [`{name}`](#{slug(name)})"
        if link_per_applet:
            entry_line += f" ([page](by-name/{name}.md))"
        lines.append(entry_line)
    lines.append("")
    for filename, applet in ordered:
        name = applet["name"]
        lines += render_applet(
            applet,
            manifest_file=filename,
            per_applet_link=f"by-name/{name}.md" if link_per_applet else None,
        )
    return "\n".join(lines).rstrip("\n") + "\n"


def render_per_applet_page(applet: dict, *, manifest_file: str) -> str:
    """Render a standalone Markdown reference page for a single applet."""
    name = applet["name"]
    is_core = is_core_manifest(manifest_file)
    collection = "core.md" if is_core else "non-core.md"
    collection_label = "core reference" if is_core else "non-core reference"
    lines = [
        f"<!-- Generated by tools/applet_docs.py from manifests/{manifest_file}. "
        "Do not edit by hand: change the manifest and run python3 tools/applet_docs.py. -->",
        "",
        f"[Applet index](../README.md) · [{collection_label}](../{collection}#{slug(name)})",
        "",
    ]
    lines += render_applet(
        applet,
        heading_level="#",
        manifest_file=manifest_file,
        show_source_meta=True,
    )
    return "\n".join(lines).rstrip("\n") + "\n"


def render_index_page(
    entries: list[tuple[str, dict]],
    *,
    per_applet: bool = True,
) -> str:
    """Render docs/applets/README.md indexing all manifests grouped by namespace."""
    ordered = sorted(entries, key=lambda item: (item[1]["name"], item[0]))
    core_count = sum(1 for fn, _ in ordered if is_core_manifest(fn))
    non_core_count = len(ordered) - core_count
    with_examples = sum(1 for _, app in ordered if app.get("examples"))
    missing_examples = len(ordered) - with_examples

    by_ns: dict[str, list[tuple[str, dict]]] = defaultdict(list)
    for fn, app in ordered:
        by_ns[namespace_of(app["name"])].append((fn, app))
    namespaces = sorted(by_ns)

    lines = [
        f"# {INDEX_TITLE}",
        "",
        "<!-- Generated by tools/applet_docs.py from manifests/*.json. "
        "Do not edit by hand: change the manifest and run python3 tools/applet_docs.py. -->",
        "",
        f"Complete reference generated from all {len(ordered)} manifests in `manifests/`.",
        "",
        "## Summary",
        "",
        f"- Total applets: {len(ordered)}",
        f"- Core applets (`manifests/core.*.json`): {core_count} — [core.md](core.md)",
        f"- Non-core applets: {non_core_count} — [non-core.md](non-core.md)",
        f"- Namespaces: {len(namespaces)}",
        f"- Declared examples: {with_examples} with examples, {missing_examples} without",
    ]
    if per_applet:
        lines.append("- Per-applet pages: `docs/applets/by-name/<applet>.md`")
    lines += [
        "",
        "## Namespaces",
        "",
    ]
    for ns in namespaces:
        lines.append(f"- [`{ns}`](#{slug(ns)}) ({len(by_ns[ns])})")
    lines.append("")

    for ns in namespaces:
        items = by_ns[ns]
        lines += [
            f"## {ns}",
            "",
            "| Applet | Group | Backend | Capabilities | Effects | Example | Description |",
            "| --- | --- | --- | --- | --- | --- | --- |",
        ]
        for fn, app in items:
            name = app["name"]
            is_core = is_core_manifest(fn)
            group = "core" if is_core else "non-core"
            if per_applet:
                link = f"[`{name}`](by-name/{name}.md)"
            else:
                target_page = "core.md" if is_core else "non-core.md"
                link = f"[`{name}`]({target_page}#{slug(name)})"
            contract = app.get("contract") or {}
            backend = f"`{contract.get('backend', 'unknown')}`"
            caps = ", ".join(f"`{c}`" for c in (contract.get("capabilities") or [])) or "none"
            effs = ", ".join(f"`{e}`" for e in (contract.get("effects") or [])) or "none"
            has_ex = "yes" if app.get("examples") else "no"
            desc = cell(app.get("description", ""))
            lines.append(
                f"| {link} | {group} | {backend} | {cell(caps)} | {cell(effs)} | {has_ex} | {desc} |"
            )
        lines.append("")

    return "\n".join(lines).rstrip("\n") + "\n"


def expected_outputs(root: Path, *, per_applet: bool = True) -> dict[Path, str]:
    """Return mapping of repo-relative path -> expected UTF-8 content."""
    entries = load_manifest_entries(root / "manifests", MANIFEST_GLOB)
    core_entries = [(fn, app) for fn, app in entries if is_core_manifest(fn)]
    non_core_entries = [(fn, app) for fn, app in entries if not is_core_manifest(fn)]

    outputs: dict[Path, str] = {
        INDEX_PAGE: render_index_page(entries, per_applet=per_applet),
        PAGE: render_page(
            [app for _, app in core_entries],
            title=TITLE,
            source_glob=CORE_MANIFEST_GLOB,
            group_label="core",
            entries=core_entries,
            link_per_applet=per_applet,
        ),
        NON_CORE_PAGE: render_page(
            [app for _, app in non_core_entries],
            title=NON_CORE_TITLE,
            source_glob="*.json (excluding core.*.json)",
            group_label="non-core",
            entries=non_core_entries,
            link_per_applet=per_applet,
        ),
    }

    if per_applet:
        for fn, app in entries:
            rel = BY_NAME_DIR / f"{app['name']}.md"
            outputs[rel] = render_per_applet_page(app, manifest_file=fn)

    return outputs


def _find_orphans(root: Path, expected: dict[Path, str], *, per_applet: bool) -> list[Path]:
    """Return extra .md files inside docs/applets/by-name/ that no manifest produces."""
    if not per_applet:
        return []
    by_name_abs = root / BY_NAME_DIR
    if not by_name_abs.is_dir():
        return []
    expected_by_name = {
        path for path in expected if path.parent == BY_NAME_DIR
    }
    orphans: list[Path] = []
    for candidate in sorted(by_name_abs.glob("*.md")):
        rel = candidate.relative_to(root)
        if rel not in expected_by_name:
            orphans.append(rel)
    return orphans


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=ROOT, help="repository root")
    parser.add_argument(
        "--check",
        action="store_true",
        help="fail when any committed generated page is missing, stale, or orphaned",
    )
    parser.add_argument(
        "--per-applet",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="generate/check standalone docs/applets/by-name/<applet>.md pages (default: true)",
    )
    args = parser.parse_args(argv)

    outputs = expected_outputs(args.root, per_applet=args.per_applet)
    orphans = _find_orphans(args.root, outputs, per_applet=args.per_applet)

    if args.check:
        stale: list[str] = []
        for rel, text in sorted(outputs.items()):
            target = args.root / rel
            current = None
            if target.is_file():
                current = target.read_bytes().decode("utf-8").replace("\r\n", "\n")
            if current != text:
                stale.append(rel.as_posix())
        for rel in orphans:
            stale.append(f"{rel.as_posix()} (orphan)")
        if stale:
            preview = ", ".join(stale[:10])
            suffix = f" (+{len(stale) - 10} more)" if len(stale) > 10 else ""
            print(
                f"applet docs are stale ({len(stale)} files): {preview}{suffix}; "
                "run python3 tools/applet_docs.py",
                file=sys.stderr,
            )
            return 1
        print(f"docs/applets is up to date ({len(outputs)} files)")
        return 0

    for rel, text in sorted(outputs.items()):
        target = args.root / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(text.encode("utf-8"))
    for rel in orphans:
        (args.root / rel).unlink()
    print(f"wrote {len(outputs)} files under {OUT_DIR.as_posix()} (removed {len(orphans)} orphans)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
