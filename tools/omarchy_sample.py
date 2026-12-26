"""Seeded, quota-stratified sample of Omarchy commands for the 150-command port gate (issue #397).

The sample is drawn from the pinned inventory docs/omarchy-inventory.json before any new port
is written. Band quotas are exact. Family counts are apportioned inside each size band, so
the family of every command follows its band share and no family is left out by rounding.

Run from the repository root:
    python tools/omarchy_sample.py                        write examples/omarchy-ports/sample-150.json
    python tools/omarchy_sample.py --check                exit 1 when the committed file differs
    python tools/omarchy_sample.py --progress             print campaign progress (Markdown)
    python tools/omarchy_sample.py --progress --json      print campaign progress as JSON
    python tools/omarchy_sample.py --progress --markdown --next-batch 25
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import re
import sys

SEED = 397
SAMPLE_SIZE = 150
DEFAULT_NEXT_BATCH = 25
GATE_OVER_100_MIN = 30

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
INVENTORY = os.path.join(ROOT, "docs", "omarchy-inventory.json")
OUTPUT = os.path.join(ROOT, "examples", "omarchy-ports", "sample-150.json")
PORTS_DIR = os.path.join(ROOT, "examples", "omarchy-ports")
REWRITES_DIR = os.path.join(ROOT, "examples", "omarchy-rewrites")
HELPERS_DIR = os.path.join(ROOT, "examples", "omarchy-rewrites", "helpers")

_BIN_CMD_RE = re.compile(r"\bbin/(omarchy(?:-[a-z0-9-]+)?)\b")
_OMARCHY_CMD_RE = re.compile(r"\b(omarchy-[a-z0-9-]+)\b")
_REWRITE_PREFIX_RE = re.compile(r"^\d+-")

BANDS = ("under_50", "50_to_200", "over_200")
MIDDLE_BAND = "50_to_200"
# Requested band shares from the issue. A share is a target, not a promise: the inventory
# holds fewer commands over 200 lines than the requested share, so the quota is capped.
REQUESTED_BAND_SHARE = {"under_50": 0.40, "50_to_200": 0.35, "over_200": 0.25}


def band_of(lines: int) -> str:
    if lines < 50:
        return "under_50"
    if lines <= 200:
        return MIDDLE_BAND
    return "over_200"


def family_of(path: str) -> str:
    name = os.path.basename(path)
    if name == "omarchy":
        return "omarchy"
    parts = name.split("-")
    return parts[1] if len(parts) > 1 else name


def apportion(total: int, weights: dict) -> dict:
    """Largest-remainder integer split of total in proportion to weights.

    Ties on the remainder go to the key that sorts first, so the result is deterministic.
    """
    keys = sorted(weights)
    weight_sum = sum(weights[k] for k in keys)
    exact = {k: total * weights[k] / weight_sum for k in keys}
    result = {k: int(exact[k]) for k in keys}
    left = total - sum(result.values())
    for k in sorted(keys, key=lambda k: (-(exact[k] - result[k]), k))[:left]:
        result[k] += 1
    return result


def band_quotas(band_population: dict, size: int) -> dict:
    quotas = apportion(size, REQUESTED_BAND_SHARE)
    shortfall = 0
    for band in BANDS:
        if quotas[band] > band_population[band]:
            shortfall += quotas[band] - band_population[band]
            quotas[band] = band_population[band]
    quotas[MIDDLE_BAND] += shortfall
    for band in BANDS:
        if quotas[band] > band_population[band]:
            raise ValueError(f"band {band} needs {quotas[band]} but has {band_population[band]}")
    return quotas


def load_inventory(path: str):
    with open(path, "rb") as handle:
        raw = handle.read()
    return json.loads(raw.decode("utf-8")), hashlib.sha256(raw).hexdigest()


def build_sample(inventory_path: str = INVENTORY, seed: int = SEED, size: int = SAMPLE_SIZE) -> dict:
    inventory, inventory_sha256 = load_inventory(inventory_path)
    rows = []
    seen = set()
    for entry in inventory["commands"]:
        path = entry["path"]
        if path in seen:
            raise ValueError(f"duplicate inventory path {path}")
        seen.add(path)
        rows.append({
            "path": path,
            "family": family_of(path),
            "band": band_of(entry["lines"]),
            "lines": entry["lines"],
            "sha256": entry["sha256"],
        })
    rows.sort(key=lambda row: row["path"])

    band_population = {band: 0 for band in BANDS}
    for row in rows:
        band_population[row["band"]] += 1
    quotas = band_quotas(band_population, size)

    chosen = []
    for band in BANDS:
        in_band = [row for row in rows if row["band"] == band]
        family_population = {}
        for row in in_band:
            family_population[row["family"]] = family_population.get(row["family"], 0) + 1
        family_quota = apportion(quotas[band], family_population)
        for family in sorted(family_quota):
            cell = sorted((row for row in in_band if row["family"] == family), key=lambda r: r["path"])
            # One independent generator per cell keeps each cell's draw stable if others change.
            rng = random.Random(f"{seed}:{band}:{family}")
            chosen.extend(rng.sample(cell, family_quota[family]))
    chosen.sort(key=lambda row: row["path"])

    counts_band = {band: 0 for band in BANDS}
    counts_family = {}
    for row in chosen:
        counts_band[row["band"]] += 1
        counts_family[row["family"]] = counts_family.get(row["family"], 0) + 1

    return {
        "schema": 1,
        "issue": 397,
        "seed": seed,
        "sample_size": size,
        "inventory": {
            "path": "docs/omarchy-inventory.json",
            "sha256": inventory_sha256,
            "release_tag": inventory["release_tag"],
            "commit": inventory["commit"],
            "command_count": len(rows),
        },
        "method": (
            "Band quotas from the requested 40/35/25 percent shares, capped at the band population "
            "and with any shortfall moved to the middle band. Family counts are apportioned "
            "inside each band in proportion to the band population of each family. Each band and "
            "family cell is drawn with random.Random seeded by seed, band and family name."
        ),
        "bands": {
            "under_50": "lines < 50",
            "50_to_200": "50 <= lines <= 200",
            "over_200": "lines > 200",
        },
        "population": {
            "bands": band_population,
        },
        "quotas": {
            "bands": quotas,
            "requested_band_share": REQUESTED_BAND_SHARE,
        },
        "counts": {
            "bands": counts_band,
            "families": dict(sorted(counts_family.items())),
        },
        "commands": chosen,
    }


def render(sample: dict) -> bytes:
    return (json.dumps(sample, indent=2, sort_keys=True, ensure_ascii=False) + "\n").encode("utf-8")


def _display_path(path: str) -> str:
    rel = os.path.relpath(path, ROOT).replace(os.sep, "/")
    return path.replace(os.sep, "/") if rel.startswith("..") else rel


def _pct(part: int, whole: int) -> float:
    return round(100.0 * part / whole, 2) if whole > 0 else 0.0


def _read_case_count(path: str) -> tuple[bool, int]:
    if not os.path.isfile(path):
        return False, 0
    try:
        with open(path, encoding="utf-8") as handle:
            parsed = json.load(handle)
    except (OSError, ValueError):
        return True, 0
    if isinstance(parsed, dict) and isinstance(parsed.get("cases"), list):
        return True, len(parsed["cases"])
    return True, 0


def _discover_ports(ports_dir: str) -> dict[str, list[dict]]:
    found: dict[str, list[dict]] = {}
    if not ports_dir or not os.path.isdir(ports_dir):
        return found
    for entry in sorted(os.listdir(ports_dir)):
        full = os.path.join(ports_dir, entry)
        if os.path.isdir(full):
            program = os.path.join(full, "port.program")
            if not os.path.isfile(program):
                continue
            has_case, case_count = _read_case_count(os.path.join(full, "case.json"))
            found.setdefault(entry, []).append({
                "source": "ports",
                "kind": "compared_port" if has_case else "port",
                "alias": False,
                "has_case": has_case,
                "case_count": case_count,
                "path": _display_path(program),
            })
        elif os.path.isfile(full) and entry.endswith(".program"):
            name = entry[: -len(".program")]
            found.setdefault(name, []).append({
                "source": "ports",
                "kind": "interface_port",
                "alias": False,
                "has_case": False,
                "case_count": 0,
                "path": _display_path(full),
            })
    return found


def _rewrite_command_name(program_path: str, filename: str) -> str:
    header_lines: list[str] = []
    try:
        with open(program_path, encoding="utf-8", errors="replace") as handle:
            for line in handle:
                stripped = line.strip()
                if not stripped:
                    if header_lines:
                        break
                    continue
                if stripped.startswith("#"):
                    header_lines.append(stripped)
                    if len(header_lines) >= 20:
                        break
                else:
                    break
    except OSError:
        pass
    header = "\n".join(header_lines)
    match = _BIN_CMD_RE.search(header)
    if match:
        return match.group(1)
    match = _OMARCHY_CMD_RE.search(header)
    if match:
        return match.group(1)
    stem = _REWRITE_PREFIX_RE.sub("", filename[: -len(".program")])
    return stem if stem.startswith("omarchy") else f"omarchy-{stem}"


def _discover_rewrites(rewrites_dir: str) -> dict[str, list[dict]]:
    found: dict[str, list[dict]] = {}
    if not rewrites_dir or not os.path.isdir(rewrites_dir):
        return found
    for entry in sorted(os.listdir(rewrites_dir)):
        full = os.path.join(rewrites_dir, entry)
        if not os.path.isfile(full) or not entry.endswith(".program"):
            continue
        cmd = _rewrite_command_name(full, entry)
        found.setdefault(cmd, []).append({
            "source": "rewrites",
            "kind": "rewrite",
            "alias": False,
            "has_case": False,
            "case_count": 0,
            "path": _display_path(full),
        })
    return found


def _discover_helpers(helpers_dir: str) -> dict[str, list[dict]]:
    found: dict[str, list[dict]] = {}
    if not helpers_dir or not os.path.isdir(helpers_dir):
        return found
    for entry in sorted(os.listdir(helpers_dir)):
        subdir = os.path.join(helpers_dir, entry)
        if not os.path.isdir(subdir):
            continue
        program = os.path.join(subdir, "helper.program")
        if not os.path.isfile(program):
            candidates = sorted(name for name in os.listdir(subdir) if name.endswith(".program"))
            if not candidates:
                continue
            program = os.path.join(subdir, candidates[0])
        cases_path = os.path.join(subdir, "cases.json")
        cases_data: dict = {}
        has_case = os.path.isfile(cases_path)
        if has_case:
            try:
                with open(cases_path, encoding="utf-8") as handle:
                    parsed = json.load(handle)
                if isinstance(parsed, dict):
                    cases_data = parsed
            except (OSError, ValueError):
                cases_data = {}
        omarchy_cmd = cases_data.get("omarchy_command")
        if not isinstance(omarchy_cmd, str) or not omarchy_cmd:
            omarchy_cmd = f"omarchy-{entry}"
        raw_aliases = cases_data.get("aliases", [])
        aliases = (
            [item for item in raw_aliases if isinstance(item, str) and item]
            if isinstance(raw_aliases, list)
            else []
        )
        raw_cases = cases_data.get("cases", [])
        case_count = len(raw_cases) if isinstance(raw_cases, list) else 0
        rel_program = _display_path(program)
        found.setdefault(omarchy_cmd, []).append({
            "source": "helpers",
            "kind": "helper",
            "alias": False,
            "has_case": has_case,
            "case_count": case_count,
            "path": rel_program,
        })
        for alias in sorted(set(aliases)):
            if alias == omarchy_cmd:
                continue
            found.setdefault(alias, []).append({
                "source": "helpers",
                "kind": "helper_alias",
                "alias": True,
                "has_case": has_case,
                "case_count": case_count,
                "path": rel_program,
            })
    return found


def select_next_batch(command_rows: list[dict], families: dict[str, dict], batch_size: int) -> list[dict]:
    """Select up to batch_size remaining commands, stratified across under-represented families."""
    if batch_size < 0:
        raise ValueError(f"next_batch must be non-negative, got {batch_size}")
    if batch_size == 0:
        return []
    queues: dict[str, list[dict]] = {}
    for row in command_rows:
        if not row["ported"]:
            queues.setdefault(row["family"], []).append(row)
    for fam in queues:
        # Within each family, prioritize larger scripts first, then path for determinism.
        queues[fam].sort(key=lambda r: (-r["lines"], r["path"]))

    virtual_ported = {fam: info["ported"] for fam, info in families.items()}
    family_total = {fam: info["total"] for fam, info in families.items()}
    selected: list[dict] = []
    while len(selected) < batch_size:
        candidates = [fam for fam, items in queues.items() if items]
        if not candidates:
            break
        chosen = min(
            candidates,
            key=lambda fam: (
                virtual_ported[fam] / family_total[fam] if family_total[fam] else 1.0,
                virtual_ported[fam],
                -family_total[fam],
                -queues[fam][0]["lines"],
                fam,
            ),
        )
        row = queues[chosen].pop(0)
        selected.append({
            "rank": len(selected) + 1,
            "path": row["path"],
            "name": row["name"],
            "family": row["family"],
            "band": row["band"],
            "lines": row["lines"],
            "family_ported_before": virtual_ported[chosen],
            "family_total": family_total[chosen],
        })
        virtual_ported[chosen] += 1
    return selected


def campaign_progress(
    sample_path: str = OUTPUT,
    ports_dir: str = PORTS_DIR,
    rewrites_dir: str = REWRITES_DIR,
    helpers_dir: str = HELPERS_DIR,
    next_batch: int = DEFAULT_NEXT_BATCH,
) -> dict:
    """Cross-reference the 150-command sample against ports, rewrites, and helpers."""
    with open(sample_path, "rb") as handle:
        raw_sample = handle.read()
    sample = json.loads(raw_sample.decode("utf-8"))
    sample_sha256 = hashlib.sha256(raw_sample).hexdigest()

    by_source = {
        "ports": _discover_ports(ports_dir),
        "rewrites": _discover_rewrites(rewrites_dir),
        "helpers": _discover_helpers(helpers_dir),
    }
    discovered: dict[str, list[dict]] = {}
    for source_name in ("ports", "rewrites", "helpers"):
        for cmd, entries in by_source[source_name].items():
            discovered.setdefault(cmd, []).extend(entries)
    for cmd in discovered:
        discovered[cmd].sort(key=lambda e: (e["source"], e["kind"], e["path"]))

    sample_commands = sorted(sample["commands"], key=lambda r: r["path"])
    sample_names: set[str] = set()
    command_rows: list[dict] = []

    bands_acc = {
        band: {
            "total": 0,
            "ported": 0,
            "remaining": 0,
            "lines_total": 0,
            "lines_ported": 0,
            "lines_remaining": 0,
        }
        for band in BANDS
    }
    families_acc: dict[str, dict] = {}
    over_100_total = 0
    over_100_ported = 0
    total_lines = 0
    ported_lines = 0

    for entry in sample_commands:
        path = entry["path"]
        name = os.path.basename(path)
        family = entry["family"]
        band = entry["band"]
        lines = int(entry["lines"])
        sample_names.add(name)

        artifacts = discovered.get(name, [])
        ported = bool(artifacts)
        sources = sorted({item["source"] for item in artifacts})
        has_case = any(item["has_case"] for item in artifacts)
        case_count = sum(item["case_count"] for item in artifacts if not item["alias"])
        if ported and case_count == 0:
            case_count = sum(item["case_count"] for item in artifacts)

        command_rows.append({
            "path": path,
            "name": name,
            "family": family,
            "band": band,
            "lines": lines,
            "sha256": entry["sha256"],
            "ported": ported,
            "sources": sources,
            "has_case": has_case,
            "case_count": case_count,
            "artifacts": artifacts,
        })

        total_lines += lines
        if lines > 100:
            over_100_total += 1
        if band not in bands_acc:
            bands_acc[band] = {
                "total": 0,
                "ported": 0,
                "remaining": 0,
                "lines_total": 0,
                "lines_ported": 0,
                "lines_remaining": 0,
            }
        band_bucket = bands_acc[band]
        band_bucket["total"] += 1
        band_bucket["lines_total"] += lines

        fam_bucket = families_acc.setdefault(family, {
            "total": 0,
            "ported": 0,
            "remaining": 0,
            "lines_total": 0,
            "lines_ported": 0,
            "lines_remaining": 0,
            "ported_commands": [],
            "remaining_commands": [],
        })
        fam_bucket["total"] += 1
        fam_bucket["lines_total"] += lines

        if ported:
            ported_lines += lines
            if lines > 100:
                over_100_ported += 1
            band_bucket["ported"] += 1
            band_bucket["lines_ported"] += lines
            fam_bucket["ported"] += 1
            fam_bucket["lines_ported"] += lines
            fam_bucket["ported_commands"].append(name)
        else:
            band_bucket["remaining"] += 1
            band_bucket["lines_remaining"] += lines
            fam_bucket["remaining"] += 1
            fam_bucket["lines_remaining"] += lines
            fam_bucket["remaining_commands"].append(name)

    bands_out = {}
    for band in list(BANDS) + sorted(b for b in bands_acc if b not in BANDS):
        bucket = bands_acc[band]
        bands_out[band] = {
            **bucket,
            "completion_pct": _pct(bucket["ported"], bucket["total"]),
            "line_completion_pct": _pct(bucket["lines_ported"], bucket["lines_total"]),
        }

    families_out = {}
    for family in sorted(families_acc):
        bucket = families_acc[family]
        bucket["ported_commands"].sort()
        bucket["remaining_commands"].sort()
        families_out[family] = {
            **bucket,
            "completion_pct": _pct(bucket["ported"], bucket["total"]),
            "line_completion_pct": _pct(bucket["lines_ported"], bucket["lines_total"]),
        }

    sample_size = len(command_rows)
    ported_count = sum(1 for row in command_rows if row["ported"])
    remaining_count = sample_size - ported_count
    gate_target = int(sample.get("sample_size", sample_size))
    gate_met = sample_size > 0 and ported_count >= gate_target
    over_100_gate_met = over_100_ported >= GATE_OVER_100_MIN

    sources_summary = {}
    for source_name in ("ports", "rewrites", "helpers"):
        cmds = set(by_source[source_name])
        sources_summary[source_name] = {
            "discovered_commands": len(cmds),
            "in_sample_commands": len(cmds & sample_names),
        }

    unmatched_ports = sorted(set(discovered) - sample_names)
    batch = select_next_batch(command_rows, families_out, next_batch)

    return {
        "schema": 1,
        "issue": int(sample.get("issue", 397)),
        "sample": {
            "path": _display_path(sample_path),
            "sha256": sample_sha256,
            "seed": sample.get("seed"),
            "sample_size": sample_size,
            "family_count": len(families_out),
            "lines_total": total_lines,
            "over_100_count": over_100_total,
        },
        "summary": {
            "gate_name": "150-command gate",
            "gate_target": gate_target,
            "gate_status": "met" if gate_met else "not_met",
            "gate_met": gate_met,
            "ported_count": ported_count,
            "remaining_count": remaining_count,
            "completion_pct": _pct(ported_count, sample_size),
            "lines_total": total_lines,
            "lines_ported": ported_lines,
            "lines_remaining": total_lines - ported_lines,
            "line_completion_pct": _pct(ported_lines, total_lines),
            "over_100_min": GATE_OVER_100_MIN,
            "over_100_total": over_100_total,
            "over_100_ported": over_100_ported,
            "over_100_remaining": over_100_total - over_100_ported,
            "over_100_gate_met": over_100_gate_met,
            "discovered_unique_commands": len(discovered),
            "unmatched_ported_commands": len(unmatched_ports),
        },
        "sources": sources_summary,
        "bands": bands_out,
        "families": families_out,
        "next_batch_size": next_batch,
        "next_batch": batch,
        "unmatched_ports": unmatched_ports,
        "commands": command_rows,
    }


def render_progress_json(progress: dict) -> str:
    return json.dumps(progress, indent=2, sort_keys=True, ensure_ascii=False) + "\n"


def render_progress_markdown(progress: dict) -> str:
    summary = progress["summary"]
    sample_meta = progress["sample"]
    gate_label = "met" if summary["gate_met"] else "not met"
    over_100_label = "met" if summary["over_100_gate_met"] else "not met"
    lines = [
        f"# Omarchy 150-command port campaign progress (issue #{progress['issue']})",
        "",
        f"Sample: `{sample_meta['path']}` (`sha256:{sample_meta['sha256'][:12]}`, "
        f"seed `{sample_meta['seed']}`, {sample_meta['sample_size']} commands across "
        f"{sample_meta['family_count']} families).",
        "",
        "## Summary",
        "",
        "| Metric | Value |",
        "| --- | --- |",
        f"| Gate (`{summary['gate_name']}`) | {summary['ported_count']} / {summary['gate_target']} ({gate_label}) |",
        f"| Remaining in sample | {summary['remaining_count']} |",
        f"| Completion | {summary['completion_pct']:.2f}% |",
        f"| Lines ported | {summary['lines_ported']} / {summary['lines_total']} ({summary['line_completion_pct']:.2f}%) |",
        f"| Over-100-line sampled commands ported | {summary['over_100_ported']} / {summary['over_100_total']} (min {summary['over_100_min']}: {over_100_label}) |",
        f"| Total unique ported commands discovered | {summary['discovered_unique_commands']} ({summary['unmatched_ported_commands']} outside sample) |",
        "",
        "## Sources",
        "",
        "| Source | Discovered commands | In sample |",
        "| --- | ---: | ---: |",
    ]
    for source_name in ("ports", "rewrites", "helpers"):
        src = progress["sources"][source_name]
        lines.append(f"| `{source_name}` | {src['discovered_commands']} | {src['in_sample_commands']} |")

    lines.extend([
        "",
        "## Size bands",
        "",
        "| Band | Ported | Total | Remaining | Completion | Lines ported | Lines total |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ])
    for band in progress["bands"]:
        b = progress["bands"][band]
        lines.append(
            f"| `{band}` | {b['ported']} | {b['total']} | {b['remaining']} | "
            f"{b['completion_pct']:.2f}% | {b['lines_ported']} | {b['lines_total']} |"
        )

    lines.extend([
        "",
        "## Families",
        "",
        "| Family | Ported | Total | Remaining | Completion | Lines ported | Lines total |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ])
    for family, info in progress["families"].items():
        lines.append(
            f"| `{family}` | {info['ported']} | {info['total']} | {info['remaining']} | "
            f"{info['completion_pct']:.2f}% | {info['lines_ported']} | {info['lines_total']} |"
        )

    lines.extend([
        "",
        f"## Next prioritized batch ({len(progress['next_batch'])} of {progress['next_batch_size']} requested)",
        "",
    ])
    if not progress["next_batch"]:
        lines.append("No remaining commands in the sample.")
    else:
        lines.extend([
            "| # | Command | Family | Band | Lines | Family progress |",
            "| ---: | --- | --- | --- | ---: | ---: |",
        ])
        for item in progress["next_batch"]:
            lines.append(
                f"| {item['rank']} | `{item['name']}` | `{item['family']}` | `{item['band']}` | "
                f"{item['lines']} | {item['family_ported_before']}/{item['family_total']} |"
            )

    return "\n".join(lines) + "\n"


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--check", action="store_true", help="fail when the committed sample differs")
    parser.add_argument(
        "--progress",
        action="store_true",
        help="report reproducible campaign progress against the 150-command sample",
    )
    fmt = parser.add_mutually_exclusive_group()
    fmt.add_argument("--json", action="store_true", help="emit --progress output as JSON")
    fmt.add_argument("--markdown", action="store_true", help="emit --progress output as Markdown")
    parser.add_argument(
        "--next-batch",
        type=int,
        default=DEFAULT_NEXT_BATCH,
        help=f"number of commands to select for the stratified next batch (default: {DEFAULT_NEXT_BATCH})",
    )
    parser.add_argument("--sample", default=OUTPUT, help="path to sample-150.json")
    parser.add_argument("--ports", default=PORTS_DIR, help="path to examples/omarchy-ports")
    parser.add_argument("--rewrites", default=REWRITES_DIR, help="path to examples/omarchy-rewrites")
    parser.add_argument("--helpers", default=HELPERS_DIR, help="path to examples/omarchy-rewrites/helpers")
    args = parser.parse_args(argv)
    if (args.json or args.markdown) and not args.progress:
        parser.error("--json and --markdown require --progress")
    if args.next_batch < 0:
        parser.error("--next-batch must be non-negative")
    if args.progress:
        report = campaign_progress(
            sample_path=args.sample,
            ports_dir=args.ports,
            rewrites_dir=args.rewrites,
            helpers_dir=args.helpers,
            next_batch=args.next_batch,
        )
        if args.json:
            sys.stdout.write(render_progress_json(report))
        else:
            sys.stdout.write(render_progress_markdown(report))
        return 0
    expected = render(build_sample())
    if args.check:
        try:
            with open(OUTPUT, "rb") as handle:
                committed = handle.read()
        except FileNotFoundError:
            print(f"missing {OUTPUT}", file=sys.stderr)
            return 1
        if committed != expected:
            print(f"{OUTPUT} differs from the seeded sample; regenerate it", file=sys.stderr)
            return 1
        print("sample matches")
        return 0
    with open(OUTPUT, "wb") as handle:
        handle.write(expected)
    print(f"wrote {OUTPUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
