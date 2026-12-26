#!/usr/bin/env python3
"""CPU-specific Linux build definitions, runtime feature detection, fallback
dispatch wrapper generation, and paired speedup/size-overhead gate evaluation.

Companion to tools/bash_compare.py and tools/compare_latency.py for GitHub
issue #290 ("Perf (codegen): Ship CPU-specific Linux builds with a baseline
fallback").

Subcommands:
  matrix     Emit build matrix JSON for Linux x86_64 / aarch64 microarch tiers.
  detect     Detect the highest safe CPU tier from /proc/cpuinfo flags.
  rustflags  Emit exact RUSTFLAGS for a named CPU tier (rejects native).
  wrapper    Generate a conservative POSIX sh fallback dispatch launcher.
  evaluate   Evaluate candidate CPU tiers vs baseline for speedup & size gates.

Python 3.9+, standard library only.
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shlex
import shutil
import stat
import statistics
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable, Mapping, Sequence

SCHEMA_VERSION = 1
DEFAULT_MIN_SPEEDUP_PCT = 5.0
DEFAULT_MAX_SIZE_GROWTH_PCT = 10.0
DEFAULT_CPUINFO_PATH = Path("/proc/cpuinfo")

# Exact Linux /proc/cpuinfo flag requirements (cumulative, conservative).
# Matches the x86-64 psABI microarchitecture feature levels.
X86_64_V1_FLAGS: tuple[str, ...] = (
    "cmov",
    "cx8",
    "fpu",
    "fxsr",
    "mmx",
    "sse",
    "sse2",
    "syscall",
)
X86_64_V2_FLAGS: tuple[str, ...] = X86_64_V1_FLAGS + (
    "cx16",
    "lahf_lm",
    "pni",
    "popcnt",
    "sse4_1",
    "sse4_2",
    "ssse3",
)
X86_64_V3_FLAGS: tuple[str, ...] = X86_64_V2_FLAGS + (
    "abm",
    "avx",
    "avx2",
    "bmi1",
    "bmi2",
    "f16c",
    "fma",
    "movbe",
    "xsave",
)
X86_64_V4_FLAGS: tuple[str, ...] = X86_64_V3_FLAGS + (
    "avx512bw",
    "avx512cd",
    "avx512dq",
    "avx512f",
    "avx512vl",
)

# Linux /proc/cpuinfo Features tokens for aarch64.
AARCH64_BASELINE_FLAGS: tuple[str, ...] = (
    "asimd",
    "fp",
)
AARCH64_ARMV8_2_A_FLAGS: tuple[str, ...] = AARCH64_BASELINE_FLAGS + (
    "asimdrdm",
    "atomics",
    "crc32",
    "dcpop",
)
AARCH64_NEOVERSE_N1_FLAGS: tuple[str, ...] = AARCH64_ARMV8_2_A_FLAGS + (
    "asimddp",
    "asimdhp",
    "fphp",
    "lrcpc",
)


@dataclass(frozen=True)
class CpuLevel:
    """Definition of a Linux CPU microarchitecture build tier."""

    name: str
    arch: str
    rank: int
    rustflags: str
    required_flags: tuple[str, ...]
    binary_suffix: str
    shippable: bool
    description: str

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "arch": self.arch,
            "rank": self.rank,
            "rustflags": self.rustflags,
            "required_flags": list(self.required_flags),
            "binary_suffix": self.binary_suffix,
            "shippable": self.shippable,
            "description": self.description,
        }


X86_64_LEVELS: tuple[CpuLevel, ...] = (
    CpuLevel(
        name="x86-64",
        arch="x86_64",
        rank=0,
        rustflags="-C target-cpu=x86-64",
        required_flags=X86_64_V1_FLAGS,
        binary_suffix="x86-64",
        shippable=True,
        description="Portable x86-64-v1 baseline (SSE2).",
    ),
    CpuLevel(
        name="x86-64-v2",
        arch="x86_64",
        rank=1,
        rustflags="-C target-cpu=x86-64-v2",
        required_flags=X86_64_V2_FLAGS,
        binary_suffix="x86-64-v2",
        shippable=True,
        description="x86-64-v2 (SSE4.2, POPCNT, SSSE3, CMPXCHG16B).",
    ),
    CpuLevel(
        name="x86-64-v3",
        arch="x86_64",
        rank=2,
        rustflags="-C target-cpu=x86-64-v3",
        required_flags=X86_64_V3_FLAGS,
        binary_suffix="x86-64-v3",
        shippable=True,
        description="x86-64-v3 (AVX2, BMI1/BMI2, FMA, F16C, LZCNT/ABM, MOVBE).",
    ),
    CpuLevel(
        name="x86-64-v4",
        arch="x86_64",
        rank=3,
        rustflags="-C target-cpu=x86-64-v4",
        required_flags=X86_64_V4_FLAGS,
        binary_suffix="x86-64-v4",
        shippable=False,
        description="x86-64-v4 (AVX-512F/BW/CD/DQ/VL; detection and opt-in only).",
    ),
)

AARCH64_LEVELS: tuple[CpuLevel, ...] = (
    CpuLevel(
        name="baseline",
        arch="aarch64",
        rank=0,
        rustflags="-C target-cpu=generic",
        required_flags=AARCH64_BASELINE_FLAGS,
        binary_suffix="baseline",
        shippable=True,
        description="Portable aarch64 ARMv8-A baseline (FP, ASIMD).",
    ),
    CpuLevel(
        name="armv8.2-a",
        arch="aarch64",
        rank=1,
        rustflags="-C target-cpu=generic -C target-feature=+v8.2a",
        required_flags=AARCH64_ARMV8_2_A_FLAGS,
        binary_suffix="armv8.2-a",
        shippable=True,
        description="ARMv8.2-A (LSE atomics, CRC32, RDM, DPB/dcpop).",
    ),
    CpuLevel(
        name="neoverse-n1",
        arch="aarch64",
        rank=2,
        rustflags="-C target-cpu=neoverse-n1",
        required_flags=AARCH64_NEOVERSE_N1_FLAGS,
        binary_suffix="neoverse-n1",
        shippable=True,
        description="ARM Neoverse N1 (ARMv8.2-A + DotProd, FP16, RCpc).",
    ),
)

LEVELS_BY_ARCH: dict[str, tuple[CpuLevel, ...]] = {
    "x86_64": X86_64_LEVELS,
    "aarch64": AARCH64_LEVELS,
}

_ARCH_ALIASES: dict[str, str] = {
    "x86_64": "x86_64",
    "amd64": "x86_64",
    "x86-64": "x86_64",
    "aarch64": "aarch64",
    "arm64": "aarch64",
}

_SAFE_TOKEN_RE = re.compile(r"^[A-Za-z0-9._+-]+$")
_NATIVE_TARGET_RE = re.compile(r"(?:^|\s)(?:-C\s*)?target-cpu\s*=\s*native(?:\s|$)")


def normalize_arch(arch: str) -> str:
    """Normalize architecture name to 'x86_64' or 'aarch64'."""
    key = arch.strip().lower()
    if key not in _ARCH_ALIASES:
        raise ValueError(f"unsupported architecture: {arch!r}")
    return _ARCH_ALIASES[key]


def get_levels(arch: str, *, include_experimental: bool = True) -> tuple[CpuLevel, ...]:
    """Return ordered CPU levels (baseline first) for an architecture."""
    norm = normalize_arch(arch)
    levels = LEVELS_BY_ARCH[norm]
    if include_experimental:
        return levels
    return tuple(level for level in levels if level.shippable)


def get_level(name: str, *, arch: str | None = None) -> CpuLevel:
    """Look up a CpuLevel by name (and optional architecture)."""
    normalized_name = name.strip().lower()
    if arch is not None:
        candidates = get_levels(arch, include_experimental=True)
    else:
        candidates = X86_64_LEVELS + AARCH64_LEVELS
    for level in candidates:
        if level.name.lower() == normalized_name:
            return level
    scope = f" for arch {arch!r}" if arch else ""
    raise ValueError(f"unknown CPU level {name!r}{scope}")


def get_baseline_level(arch: str) -> CpuLevel:
    """Return the rank-0 baseline CpuLevel for an architecture."""
    return min(get_levels(arch, include_experimental=True), key=lambda lvl: lvl.rank)


def generate_rustflags(
    level_name: str,
    *,
    arch: str | None = None,
    extra_flags: Sequence[str] = (),
) -> str:
    """Generate exact RUSTFLAGS for a CPU level, rejecting target-cpu=native."""
    level = get_level(level_name, arch=arch)
    parts = [level.rustflags]
    for raw in extra_flags:
        flag = raw.strip()
        if not flag:
            continue
        if _NATIVE_TARGET_RE.search(flag):
            raise ValueError(
                "target-cpu=native is prohibited for distributable builds; "
                "use an explicit microarchitecture level instead"
            )
        parts.append(flag)
    return " ".join(parts)


def build_matrix(
    arch: str = "all",
    *,
    binary_basename: str = "execute",
    include_experimental: bool = False,
) -> list[dict[str, Any]]:
    """Return build matrix descriptors for the requested architecture(s)."""
    if arch == "all":
        arches = ("x86_64", "aarch64")
    else:
        arches = (normalize_arch(arch),)
    entries: list[dict[str, Any]] = []
    for target_arch in arches:
        for level in get_levels(target_arch, include_experimental=include_experimental):
            item = level.to_dict()
            item["binary_name"] = f"{binary_basename}-{level.binary_suffix}"
            entries.append(item)
    return entries


def parse_cpuinfo_flags(cpuinfo_text: str, *, arch: str = "x86_64") -> frozenset[str]:
    """Parse /proc/cpuinfo text conservatively across all CPU entries.

    Takes the intersection of flags/Features reported across all processor
    blocks so heterogeneous systems never select an unsupported tier.
    """
    norm = normalize_arch(arch)
    key_prefix = "flags" if norm == "x86_64" else "features"
    per_cpu_sets: list[frozenset[str]] = []
    for raw_line in cpuinfo_text.splitlines():
        if ":" not in raw_line:
            continue
        key, value = raw_line.split(":", 1)
        if key.strip().lower() == key_prefix:
            tokens = frozenset(tok.lower() for tok in value.split() if tok)
            per_cpu_sets.append(tokens)
    if not per_cpu_sets:
        return frozenset()
    common = set(per_cpu_sets[0])
    for cpu_set in per_cpu_sets[1:]:
        common.intersection_update(cpu_set)
    return frozenset(common)


def _normalize_flags(flags: Iterable[str] | str, *, arch: str) -> frozenset[str]:
    if isinstance(flags, str):
        if ":" in flags and any(
            line.split(":", 1)[0].strip().lower() in ("flags", "features")
            for line in flags.splitlines()
            if ":" in line
        ):
            return parse_cpuinfo_flags(flags, arch=arch)
        return frozenset(tok.lower() for tok in flags.split() if tok)
    return frozenset(tok.strip().lower() for tok in flags if isinstance(tok, str) and tok.strip())


def detect_x86_64_level(flags: Iterable[str] | str) -> str:
    """Return the highest x86-64 microarchitecture level supported by flags.

    Checks x86-64-v4 down to x86-64-v2 and conservatively falls back to
    'x86-64' (baseline) whenever any required flag is absent or input is empty.
    """
    flag_set = _normalize_flags(flags, arch="x86_64")
    for level in sorted(X86_64_LEVELS, key=lambda lvl: lvl.rank, reverse=True):
        if set(level.required_flags).issubset(flag_set):
            return level.name
    return "x86-64"


def detect_aarch64_level(flags: Iterable[str] | str) -> str:
    """Return the highest aarch64 level supported by /proc/cpuinfo Features.

    Checks neoverse-n1 down to armv8.2-a and conservatively falls back to
    'baseline' whenever any required feature is absent or input is empty.
    """
    flag_set = _normalize_flags(flags, arch="aarch64")
    for level in sorted(AARCH64_LEVELS, key=lambda lvl: lvl.rank, reverse=True):
        if set(level.required_flags).issubset(flag_set):
            return level.name
    return "baseline"


def detect_cpu_level(
    cpuinfo_path: str | Path = DEFAULT_CPUINFO_PATH,
    *,
    arch: str | None = None,
) -> dict[str, Any]:
    """Detect the safe CPU build tier from a /proc/cpuinfo file."""
    raw_arch = arch if arch is not None else platform.machine()
    try:
        norm_arch = normalize_arch(raw_arch)
    except ValueError:
        return {
            "arch": raw_arch,
            "supported_arch": False,
            "level": "baseline",
            "rustflags": "",
            "flags_count": 0,
            "source": str(cpuinfo_path),
            "fallback": True,
        }

    baseline = get_baseline_level(norm_arch)
    try:
        text = Path(cpuinfo_path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return {
            "arch": norm_arch,
            "supported_arch": True,
            "level": baseline.name,
            "rustflags": baseline.rustflags,
            "flags_count": 0,
            "source": str(cpuinfo_path),
            "fallback": True,
        }

    flags = parse_cpuinfo_flags(text, arch=norm_arch)
    if norm_arch == "x86_64":
        detected = detect_x86_64_level(flags)
    else:
        detected = detect_aarch64_level(flags)
    level_obj = get_level(detected, arch=norm_arch)
    return {
        "arch": norm_arch,
        "supported_arch": True,
        "level": level_obj.name,
        "rank": level_obj.rank,
        "rustflags": level_obj.rustflags,
        "flags_count": len(flags),
        "source": str(cpuinfo_path),
        "fallback": level_obj.rank == 0 and len(flags) == 0,
    }


def select_variant_binary(
    available_binaries: Mapping[str, str | Path],
    detected_level: str,
    *,
    arch: str = "x86_64",
) -> tuple[str, str]:
    """Select the highest safe executable binary for detected_level.

    Returns (selected_level_name, binary_path). Falls back cleanly to lower
    tiers down to baseline if the detected tier artifact is not present.
    Raises FileNotFoundError if no compatible binary (including baseline) is
    available.
    """
    norm_arch = normalize_arch(arch)
    try:
        target = get_level(detected_level, arch=norm_arch)
        max_rank = target.rank
    except ValueError:
        max_rank = 0

    candidates = [
        lvl
        for lvl in sorted(
            get_levels(norm_arch, include_experimental=True),
            key=lambda item: item.rank,
            reverse=True,
        )
        if lvl.rank <= max_rank
    ]
    for lvl in candidates:
        if lvl.name in available_binaries:
            return lvl.name, str(available_binaries[lvl.name])

    raise FileNotFoundError(
        f"no compatible binary found for arch={norm_arch} detected_level={detected_level!r}"
    )


def _sh_has_all_flags_expr(flags: Sequence[str]) -> str:
    return " && ".join(f'has_flag "{flag}"' for flag in flags)


def generate_dispatch_wrapper(
    *,
    binary_basename: str = "execute",
    arch: str = "x86_64",
    levels: Sequence[CpuLevel] | None = None,
    install_dir: str | Path | None = None,
    cpuinfo_path: str | Path = DEFAULT_CPUINFO_PATH,
    override_env: str = "EXECUTE_CPU_VARIANT",
) -> str:
    """Generate a conservative POSIX sh fallback dispatch launcher script.

    The script intersects CPU flags across all /proc/cpuinfo entries, selects
    the highest installed tier binary supported by the host CPU, and always
    falls back cleanly to the baseline binary. It execs the chosen binary so
    arguments, streams, and exit status match identically.
    """
    if not _SAFE_TOKEN_RE.match(binary_basename):
        raise ValueError(f"unsafe binary_basename: {binary_basename!r}")
    if not re.match(r"^[A-Z_][A-Z0-9_]*$", override_env):
        raise ValueError(f"unsafe override_env: {override_env!r}")

    norm_arch = normalize_arch(arch)
    selected_levels = (
        tuple(levels)
        if levels is not None
        else get_levels(norm_arch, include_experimental=False)
    )
    if not selected_levels:
        raise ValueError("at least one CPU level is required")
    baseline = min(selected_levels, key=lambda lvl: lvl.rank)
    if baseline.rank != 0:
        raise ValueError("levels must include a rank-0 baseline tier for fallback")

    ordered_desc = sorted(selected_levels, key=lambda lvl: lvl.rank, reverse=True)
    non_baseline_desc = [lvl for lvl in ordered_desc if lvl.rank > 0]
    cpuinfo_key = "flags" if norm_arch == "x86_64" else "features"
    cpuinfo_quoted = shlex.quote(str(cpuinfo_path))
    if install_dir is not None:
        bin_dir_line = f"BIN_DIR={shlex.quote(str(install_dir))}"
    else:
        bin_dir_line = 'BIN_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"'

    lines: list[str] = [
        "#!/bin/sh",
        f"# Auto-generated conservative CPU dispatch wrapper for {binary_basename} ({norm_arch}).",
        "# Selects the highest supported installed tier and always falls back to baseline.",
        "set -eu",
        "",
        bin_dir_line,
        f"CPUINFO={cpuinfo_quoted}",
        f"BASELINE_BIN=\"$BIN_DIR/{binary_basename}-{baseline.binary_suffix}\"",
        f"EXPECTED_ARCH={shlex.quote(norm_arch)}",
        "",
        "read_common_flags() {",
        "  if [ ! -r \"$CPUINFO\" ]; then",
        "    return 0",
        "  fi",
        f"  awk -F: -v key={shlex.quote(cpuinfo_key)} '",
        "    {",
        "      k = $1",
        '      gsub(/^[[:space:]]+|[[:space:]]+$/, "", k)',
        "      if (tolower(k) == key) {",
        "        seen++",
        "        n = split(tolower($2), arr, /[[:space:]]+/)",
        '        delete cur',
        "        for (i = 1; i <= n; i++) {",
        '          if (arr[i] != "") cur[arr[i]] = 1',
        "        }",
        "        if (seen == 1) {",
        "          for (f in cur) common[f] = 1",
        "        } else {",
        "          for (f in common) {",
        "            if (!(f in cur)) delete common[f]",
        "          }",
        "        }",
        "      }",
        "    }",
        "    END {",
        '      out = ""',
        "      for (f in common) out = out f \" \"",
        "      print out",
        "    }",
        "  ' \"$CPUINFO\" 2>/dev/null || true",
        "}",
        "",
        "has_flag() {",
        '  case " $CPU_FLAGS " in',
        '    *" $1 "*) return 0 ;;',
        "    *) return 1 ;;",
        "  esac",
        "}",
        "",
        "try_exec() {",
        '  if [ -x "$1" ]; then',
        '    TARGET="$1"',
        "    return 0",
        "  fi",
        "  return 1",
        "}",
        "",
        'TARGET=""',
        f"OVERRIDE=\"${{{override_env}:-}}\"",
        'if [ "$OVERRIDE" = "baseline" ] || [ "$OVERRIDE" = "'
        + baseline.name
        + '" ]; then',
        '  try_exec "$BASELINE_BIN" || true',
        "fi",
        "",
        'if [ -z "$TARGET" ]; then',
        '  HOST_ARCH="$(uname -m 2>/dev/null || true)"',
        '  if [ "$HOST_ARCH" = "$EXPECTED_ARCH" ]; then',
        '    CPU_FLAGS="$(read_common_flags)"',
        '    if [ -n "$OVERRIDE" ]; then',
        '      case "$OVERRIDE" in',
    ]

    for lvl in non_baseline_desc:
        expr = _sh_has_all_flags_expr(lvl.required_flags)
        cand = f"$BIN_DIR/{binary_basename}-{lvl.binary_suffix}"
        lines.extend(
            [
                f"        {shlex.quote(lvl.name)})",
                f"          if {expr}; then",
                f'            try_exec "{cand}" || true',
                "          fi",
                "          ;;",
            ]
        )

    lines.extend(
        [
            "        *)",
            "          ;;",
            "      esac",
            "    fi",
            '    if [ -z "$TARGET" ]; then',
        ]
    )

    for lvl in non_baseline_desc:
        expr = _sh_has_all_flags_expr(lvl.required_flags)
        cand = f"$BIN_DIR/{binary_basename}-{lvl.binary_suffix}"
        lines.extend(
            [
                f'      if [ -z "$TARGET" ] && {expr}; then',
                f'        try_exec "{cand}" || true',
                "      fi",
            ]
        )

    lines.extend(
        [
            "    fi",
            "  fi",
            "fi",
            "",
            'if [ -z "$TARGET" ]; then',
            '  try_exec "$BASELINE_BIN" || true',
            "fi",
            "",
            'if [ -z "$TARGET" ]; then',
            f'  printf "error: no executable {binary_basename} binary found in %s\\n" "$BIN_DIR" >&2',
            "  exit 127",
            "fi",
            "",
            'exec "$TARGET" "$@"',
            "",
        ]
    )
    return "\n".join(lines)


def write_dispatch_wrapper(output_path: str | Path, **kwargs: Any) -> Path:
    """Write the generated POSIX sh dispatch wrapper and mark it executable."""
    out = Path(output_path)
    out.parent.mkdir(parents=True, exist_ok=True)
    script = generate_dispatch_wrapper(**kwargs)
    out.write_text(script, encoding="utf-8")
    mode = out.stat().st_mode
    out.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return out


def parse_size_a_text(text: str) -> dict[str, Any]:
    """Parse `size -A` output into section sizes and summary byte counts."""
    sections: dict[str, int] = {}
    total_bytes: int | None = None
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        total_match = re.match(r"^Total\s+(\d+)\s*$", line)
        if total_match:
            total_bytes = int(total_match.group(1))
            continue
        sec_match = re.match(r"^(\S+)\s+(\d+)\s+(?:0x[0-9a-fA-F]+|\d+)\s*$", line)
        if sec_match:
            name = sec_match.group(1)
            size = int(sec_match.group(2))
            if name.lower() == "section":
                continue
            sections[name] = size
    if total_bytes is None and sections:
        total_bytes = sum(sections.values())
    return {
        "text_bytes": sections.get(".text"),
        "rodata_bytes": sections.get(".rodata"),
        "data_bytes": sections.get(".data"),
        "bss_bytes": sections.get(".bss"),
        "total_bytes": total_bytes,
        "sections": sections,
    }


def extract_single_report(
    data: Mapping[str, Any],
) -> tuple[dict[str, float], int | None, dict[str, Any] | None]:
    """Extract ({scenario: median_ms}, size_bytes, sections) from a report dict.

    Supports both tools/bash_compare.py JSON and simplified
    {"latencies": {...}, "size_bytes": N, "sections": {...}} dicts.
    """
    latencies: dict[str, float] = {}
    results = data.get("results")
    if isinstance(results, list):
        for row in results:
            if not isinstance(row, Mapping):
                continue
            key = row.get("key")
            execute = row.get("execute")
            if isinstance(key, str) and isinstance(execute, Mapping):
                median_ms = execute.get("median_ms")
                if isinstance(median_ms, (int, float)) and not isinstance(median_ms, bool):
                    latencies[key] = float(median_ms)
    elif isinstance(results, Mapping):
        for key, value in results.items():
            if isinstance(key, str) and isinstance(value, Mapping):
                median_ms = value.get("median_ms")
                if isinstance(median_ms, (int, float)) and not isinstance(median_ms, bool):
                    latencies[key] = float(median_ms)

    raw_lat = data.get("latencies")
    if not latencies and isinstance(raw_lat, Mapping):
        for key, value in raw_lat.items():
            if isinstance(key, str) and isinstance(value, (int, float)) and not isinstance(value, bool):
                latencies[key] = float(value)

    size_bytes: int | None = None
    sizes = data.get("sizes")
    if isinstance(sizes, Mapping):
        raw_size = sizes.get("execute")
        if isinstance(raw_size, int) and not isinstance(raw_size, bool) and raw_size > 0:
            size_bytes = raw_size
    if size_bytes is None:
        raw_size = data.get("size_bytes")
        if isinstance(raw_size, int) and not isinstance(raw_size, bool) and raw_size > 0:
            size_bytes = raw_size

    sections = data.get("sections") if isinstance(data.get("sections"), Mapping) else None
    return latencies, size_bytes, dict(sections) if sections is not None else None


def extract_paired_deltas(data: Mapping[str, Any]) -> dict[str, float]:
    """Extract {scenario: paired_delta_pct_median} from compare_latency.py JSON."""
    paired: dict[str, float] = {}
    for container_key in ("results", "scenarios"):
        container = data.get(container_key)
        if not isinstance(container, Mapping):
            continue
        for key, entry in container.items():
            if not isinstance(key, str) or not isinstance(entry, Mapping):
                continue
            d_val = entry.get("paired_delta_pct_median")
            if isinstance(d_val, (int, float)) and not isinstance(d_val, bool):
                paired[key] = float(d_val)
    return paired


def compute_speedup_pct(baseline_ms: float, candidate_ms: float) -> float:
    """Return latency speedup percentage (positive = faster, negative = slower)."""
    if baseline_ms <= 0:
        raise ValueError(f"baseline latency must be positive, got {baseline_ms}")
    if candidate_ms < 0:
        raise ValueError(f"candidate latency cannot be negative, got {candidate_ms}")
    return (baseline_ms - candidate_ms) / baseline_ms * 100.0


def evaluate_variants(
    baseline_report: Mapping[str, Any],
    candidate_reports: Mapping[str, Mapping[str, Any]],
    *,
    paired_reports: Mapping[str, Mapping[str, Any]] | None = None,
    min_speedup_pct: float = DEFAULT_MIN_SPEEDUP_PCT,
    max_size_growth_pct: float = DEFAULT_MAX_SIZE_GROWTH_PCT,
    baseline_label: str = "baseline",
) -> dict[str, Any]:
    """Evaluate one or more CPU tier builds against a baseline report.

    For each candidate variant, adopt requires:
      - at least one overlapping scenario
      - median effective speedup_pct >= min_speedup_pct (prefers paired deltas)
      - binary size delta_pct <= max_size_growth_pct (shrinkage always passes)
    """
    if min_speedup_pct < 0:
        raise ValueError("min_speedup_pct cannot be negative")
    if max_size_growth_pct < 0:
        raise ValueError("max_size_growth_pct cannot be negative")

    b_latencies, b_size, b_sections = extract_single_report(baseline_report)
    if b_size is None or b_size <= 0:
        raise ValueError("baseline report must include a positive binary size")

    variants_out: dict[str, dict[str, Any]] = {}
    adopted_candidates: list[tuple[float, str]] = []
    counts = {"adopt": 0, "reject": 0, "inconclusive": 0}

    for name in sorted(candidate_reports):
        c_report = candidate_reports[name]
        c_latencies, c_size, c_sections = extract_single_report(c_report)
        if c_size is None or c_size <= 0:
            raise ValueError(f"candidate report {name!r} must include a positive binary size")

        paired_deltas = (
            extract_paired_deltas(paired_reports[name])
            if paired_reports and name in paired_reports
            else {}
        )

        size_delta_bytes = c_size - b_size
        size_delta_pct = size_delta_bytes / b_size * 100.0
        size_ok = size_delta_pct <= max_size_growth_pct

        common_keys = sorted(set(b_latencies) & set(c_latencies))
        scenario_rows: dict[str, dict[str, Any]] = {}
        effective_speedups: list[float] = []

        for key in common_keys:
            b_ms = float(b_latencies[key])
            c_ms = float(c_latencies[key])
            median_speedup = compute_speedup_pct(b_ms, c_ms)
            delta_ms = c_ms - b_ms
            delta_pct = delta_ms / b_ms * 100.0
            paired_delta = paired_deltas.get(key)
            paired_speedup = -paired_delta if paired_delta is not None else None
            chosen_speedup = paired_speedup if paired_speedup is not None else median_speedup
            effective_speedups.append(chosen_speedup)
            scenario_rows[key] = {
                "baseline_ms": round(b_ms, 6),
                "candidate_ms": round(c_ms, 6),
                "delta_ms": round(delta_ms, 6),
                "delta_pct": round(delta_pct, 4),
                "speedup_pct": round(median_speedup, 4),
                "paired_delta_pct_median": round(paired_delta, 4) if paired_delta is not None else None,
                "paired_speedup_pct": round(paired_speedup, 4) if paired_speedup is not None else None,
                "effective_speedup_pct": round(chosen_speedup, 4),
                "source": "paired" if paired_speedup is not None else "median",
            }

        if not effective_speedups:
            median_speedup_pct: float | None = None
            min_sc_speedup: float | None = None
            max_sc_speedup: float | None = None
            speedup_ok = False
            decision = "inconclusive"
        else:
            median_speedup_pct = statistics.median(effective_speedups)
            min_sc_speedup = min(effective_speedups)
            max_sc_speedup = max(effective_speedups)
            speedup_ok = median_speedup_pct >= min_speedup_pct
            decision = "adopt" if (speedup_ok and size_ok) else "reject"
            if decision == "adopt":
                adopted_candidates.append((median_speedup_pct, name))

        counts[decision] += 1

        text_delta_bytes: int | None = None
        if (
            b_sections
            and c_sections
            and isinstance(b_sections.get("text_bytes"), int)
            and isinstance(c_sections.get("text_bytes"), int)
        ):
            text_delta_bytes = c_sections["text_bytes"] - b_sections["text_bytes"]

        variants_out[name] = {
            "baseline_label": baseline_label,
            "candidate_label": name,
            "decision": decision,
            "latency": {
                "scenario_count": len(scenario_rows),
                "median_speedup_pct": round(median_speedup_pct, 4) if median_speedup_pct is not None else None,
                "min_speedup_pct": round(min_sc_speedup, 4) if min_sc_speedup is not None else None,
                "max_speedup_pct": round(max_sc_speedup, 4) if max_sc_speedup is not None else None,
                "threshold_pct": min_speedup_pct,
                "meets_threshold": speedup_ok,
                "scenarios": scenario_rows,
            },
            "size": {
                "baseline_bytes": b_size,
                "candidate_bytes": c_size,
                "delta_bytes": size_delta_bytes,
                "delta_pct": round(size_delta_pct, 4),
                "text_delta_bytes": text_delta_bytes,
                "max_growth_pct": max_size_growth_pct,
                "meets_threshold": size_ok,
            },
        }

    recommended: str | None = None
    if adopted_candidates:
        adopted_candidates.sort(key=lambda item: (item[0], item[1]), reverse=True)
        recommended = adopted_candidates[0][1]

    return {
        "schema_version": SCHEMA_VERSION,
        "baseline_label": baseline_label,
        "thresholds": {
            "min_speedup_pct": min_speedup_pct,
            "max_size_growth_pct": max_size_growth_pct,
        },
        "recommended_variant": recommended,
        "summary": {
            "total": len(variants_out),
            "adopted": counts["adopt"],
            "rejected": counts["reject"],
            "inconclusive": counts["inconclusive"],
        },
        "variants": variants_out,
    }


def render_markdown_summary(evaluation: Mapping[str, Any]) -> str:
    """Render a concise Markdown summary suitable for GITHUB_STEP_SUMMARY."""
    thresholds = evaluation.get("thresholds", {})
    lines = [
        "### CPU variant evaluation",
        "",
        (
            f"- Baseline: `{evaluation.get('baseline_label', 'baseline')}` | "
            f"Thresholds: >= `{thresholds.get('min_speedup_pct')}%` speedup, "
            f"<= `{thresholds.get('max_size_growth_pct')}%` size growth"
        ),
        f"- Recommended variant: `{evaluation.get('recommended_variant') or 'none (keep baseline)'}`",
        "",
        "| Variant | Decision | Median speedup | Size delta | Scenarios |",
        "| --- | --- | ---: | ---: | ---: |",
    ]
    for name, entry in evaluation.get("variants", {}).items():
        lat = entry.get("latency", {})
        size = entry.get("size", {})
        med = lat.get("median_speedup_pct")
        med_str = f"{med:+.2f}%" if isinstance(med, (int, float)) else "n/a"
        delta_pct = size.get("delta_pct")
        size_str = f"{delta_pct:+.2f}%" if isinstance(delta_pct, (int, float)) else "n/a"
        lines.append(
            f"| `{name}` | `{entry.get('decision', 'unknown').upper()}` | "
            f"{med_str} | {size_str} | {lat.get('scenario_count', 0)} |"
        )
    lines.append("")
    return "\n".join(lines)


def _load_json_object(path: str | Path) -> dict[str, Any]:
    raw = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"{path}: expected JSON object")
    return raw


def _write_json(path: str | Path | None, payload: Mapping[str, Any]) -> None:
    text = json.dumps(payload, indent=2, sort_keys=False) + "\n"
    if path is None:
        sys.stdout.write(text)
    else:
        dest = Path(path)
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(text, encoding="utf-8")


def _parse_label_path_pairs(items: Sequence[str]) -> dict[str, Path]:
    parsed: dict[str, Path] = {}
    for raw in items:
        if "=" not in raw:
            raise ValueError(f"expected LABEL=PATH, got {raw!r}")
        label, path_str = raw.split("=", 1)
        label = label.strip()
        if not label or not path_str.strip():
            raise ValueError(f"expected non-empty LABEL=PATH, got {raw!r}")
        parsed[label] = Path(path_str.strip())
    return parsed


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    p_matrix = sub.add_parser("matrix", help="Emit Linux CPU tier build matrix JSON")
    p_matrix.add_argument("--arch", default="all", help="all, x86_64, or aarch64")
    p_matrix.add_argument("--binary-basename", default="execute")
    p_matrix.add_argument("--include-experimental", action="store_true")
    p_matrix.add_argument("--json-out", default=None)

    p_detect = sub.add_parser("detect", help="Detect safe CPU level from /proc/cpuinfo")
    p_detect.add_argument("--cpuinfo", default=str(DEFAULT_CPUINFO_PATH))
    p_detect.add_argument("--arch", default=None)
    p_detect.add_argument("--json-out", default=None)

    p_rf = sub.add_parser("rustflags", help="Emit exact RUSTFLAGS for a CPU level")
    p_rf.add_argument("--level", required=True)
    p_rf.add_argument("--arch", default=None)
    p_rf.add_argument("--extra-flag", action="append", default=[])

    p_wrap = sub.add_parser("wrapper", help="Generate POSIX sh fallback dispatch wrapper")
    p_wrap.add_argument("--arch", default="x86_64")
    p_wrap.add_argument("--binary-basename", default="execute")
    p_wrap.add_argument("--install-dir", default=None)
    p_wrap.add_argument("--cpuinfo", default=str(DEFAULT_CPUINFO_PATH))
    p_wrap.add_argument("--include-experimental", action="store_true")
    p_wrap.add_argument("--output", required=True)

    p_eval = sub.add_parser("evaluate", help="Evaluate candidate tiers against baseline")
    p_eval.add_argument("--baseline-json", required=True)
    p_eval.add_argument("--baseline-label", default="baseline")
    p_eval.add_argument("--candidate", action="append", required=True, help="LABEL=PATH")
    p_eval.add_argument("--paired", action="append", default=[], help="LABEL=PATH")
    p_eval.add_argument("--min-speedup-pct", type=float, default=DEFAULT_MIN_SPEEDUP_PCT)
    p_eval.add_argument("--max-size-growth-pct", type=float, default=DEFAULT_MAX_SIZE_GROWTH_PCT)
    p_eval.add_argument("--json-out", default=None)
    p_eval.add_argument("--summary-out", default=None)
    p_eval.add_argument("--require-adopt", action="store_true")

    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)

    if args.command == "matrix":
        payload = {
            "schema_version": SCHEMA_VERSION,
            "entries": build_matrix(
                args.arch,
                binary_basename=args.binary_basename,
                include_experimental=args.include_experimental,
            ),
        }
        _write_json(args.json_out, payload)
        return 0

    if args.command == "detect":
        payload = detect_cpu_level(args.cpuinfo, arch=args.arch)
        _write_json(args.json_out, payload)
        return 0

    if args.command == "rustflags":
        print(generate_rustflags(args.level, arch=args.arch, extra_flags=args.extra_flag))
        return 0

    if args.command == "wrapper":
        levels = get_levels(args.arch, include_experimental=args.include_experimental)
        write_dispatch_wrapper(
            args.output,
            binary_basename=args.binary_basename,
            arch=args.arch,
            levels=levels,
            install_dir=args.install_dir,
            cpuinfo_path=args.cpuinfo,
        )
        return 0

    if args.command == "evaluate":
        baseline = _load_json_object(args.baseline_json)
        cand_paths = _parse_label_path_pairs(args.candidate)
        paired_paths = _parse_label_path_pairs(args.paired)
        candidates = {label: _load_json_object(path) for label, path in cand_paths.items()}
        paired = {label: _load_json_object(path) for label, path in paired_paths.items()}
        report = evaluate_variants(
            baseline,
            candidates,
            paired_reports=paired or None,
            min_speedup_pct=args.min_speedup_pct,
            max_size_growth_pct=args.max_size_growth_pct,
            baseline_label=args.baseline_label,
        )
        _write_json(args.json_out, report)
        if args.summary_out:
            summary_path = Path(args.summary_out)
            summary_path.parent.mkdir(parents=True, exist_ok=True)
            with summary_path.open("a", encoding="utf-8") as fh:
                fh.write(render_markdown_summary(report))
        if args.require_adopt and report["recommended_variant"] is None:
            return 1
        return 0

    parser.error(f"unknown command: {args.command}")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
