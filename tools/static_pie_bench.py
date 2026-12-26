#!/usr/bin/env python3
"""Static-PIE vs dynamic-glibc cold-start benchmark and ELF verification tool.

Companion to tools/bash_compare.py and tools/compare_latency.py for GitHub
issue #267 ("Perf (startup): Test a static PIE release for cold-start overhead").

Features:
  - Pure-Python ELF32/ELF64 header and program-header verification
    (`ET_DYN` / `ET_EXEC`, `PT_INTERP`, `PT_DYNAMIC`, `DT_NEEDED`, `DF_1_PIE`).
  - Interleaved AB/BA cold-start wall-clock timing (fresh process execve per
    sample with configurable warmup and run counts).
  - Binary size, ELF `PT_LOAD`, optional `size -A` section sizes, peak RSS
    (via GNU `time -f %M` when available), and optional Linux `/proc` page-fault
    comparison.
  - Structured JSON and GitHub-flavored Markdown reports.
  - `--dry-run` (validate plan without executing binaries), `--elf-only`
    (verify linking mode and sizes without timing), and `--check` (enforce
    ELF invariants and any configured threshold gates with non-zero exit).

Python 3.9+, standard library only.
"""
from __future__ import annotations

import argparse
import functools
import io
import json
import os
import platform
import re
import shutil
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, BinaryIO, Callable, Mapping, Sequence

SCHEMA_VERSION = 1
DEFAULT_RUNS = 15
DEFAULT_WARMUP = 2
DEFAULT_DYNAMIC_LABEL = "dynamic-glibc"
DEFAULT_STATIC_PIE_LABEL = "static-pie"
DEFAULT_MUSL_LABEL = "musl"
DEFAULT_STATIC_PIE_RUSTFLAGS = "-C target-feature=+crt-static -C relocation-model=pie"
DEFAULT_NOOP_PROGRAM = 'use value ""\n'

# ELF constants
ELF_MAGIC = b"\x7fELF"
ELFCLASS32 = 1
ELFCLASS64 = 2
ELFDATA2LSB = 1
ELFDATA2MSB = 2

ET_NONE = 0
ET_REL = 1
ET_EXEC = 2
ET_DYN = 3
ET_CORE = 4

E_TYPE_NAMES: dict[int, str] = {
    ET_NONE: "ET_NONE",
    ET_REL: "ET_REL",
    ET_EXEC: "ET_EXEC",
    ET_DYN: "ET_DYN",
    ET_CORE: "ET_CORE",
}

E_MACHINE_NAMES: dict[int, str] = {
    3: "i386",
    40: "arm",
    62: "x86_64",
    183: "aarch64",
    243: "riscv",
}

PT_NULL = 0
PT_LOAD = 1
PT_DYNAMIC = 2
PT_INTERP = 3
PT_NOTE = 4
PT_PHDR = 6
PT_TLS = 7
PT_GNU_RELRO = 0x6474E552

DT_NULL = 0
DT_NEEDED = 1
DT_STRTAB = 5
DT_STRSZ = 10
DT_FLAGS_1 = 0x6FFFFFFB
DF_1_PIE = 0x08000000

VALID_EXPECTED_MODES = (
    "static-pie",
    "dynamic",
    "dynamic-pie",
    "dynamic-exec",
    "static",
    "any",
)

_MAX_REASONABLE_PHNUM = 1024
_MAX_REASONABLE_INTERP_LEN = 4096
_MAX_REASONABLE_DYNAMIC_BYTES = 1024 * 1024
_MAX_REASONABLE_STRTAB_BYTES = 4 * 1024 * 1024


class ElfParseError(ValueError):
    """Raised when input bytes/file are not a valid, bounded ELF binary."""


@dataclass(frozen=True)
class ProgramHeader:
    p_type: int
    p_flags: int
    p_offset: int
    p_vaddr: int
    p_paddr: int
    p_filesz: int
    p_memsz: int
    p_align: int


@dataclass(frozen=True)
class Workload:
    name: str
    args: tuple[str, ...]
    description: str = ""


RunnerFn = Callable[[Sequence[str]], tuple[float, float | None, int, str]]


def _read_exact(stream: BinaryIO, offset: int, size: int, file_size: int, what: str) -> bytes:
    if offset < 0 or size < 0 or offset + size > file_size:
        raise ElfParseError(
            f"{what} out of bounds (offset={offset}, size={size}, file_size={file_size})"
        )
    stream.seek(offset)
    data = stream.read(size)
    if len(data) != size:
        raise ElfParseError(f"short read for {what}: expected {size} bytes, got {len(data)}")
    return data


def _vaddr_to_offset(
    vaddr: int,
    load_segments: Sequence[ProgramHeader],
    file_size: int,
) -> int | None:
    for seg in load_segments:
        if seg.p_filesz <= 0:
            continue
        if seg.p_vaddr <= vaddr < seg.p_vaddr + seg.p_filesz:
            file_off = seg.p_offset + (vaddr - seg.p_vaddr)
            if 0 <= file_off < file_size:
                return file_off
    return None


def _read_c_string(buf: bytes, offset: int) -> str | None:
    if offset < 0 or offset >= len(buf):
        return None
    end = buf.find(b"\x00", offset)
    raw = buf[offset:] if end == -1 else buf[offset:end]
    return raw.decode("utf-8", errors="replace")


def _parse_dynamic_section(
    stream: BinaryIO,
    dyn_seg: ProgramHeader,
    load_segments: Sequence[ProgramHeader],
    *,
    elf_class: int,
    endian: str,
    file_size: int,
) -> tuple[list[int], list[str], int | None, list[str]]:
    """Parse PT_DYNAMIC for DT_NEEDED entries and DT_FLAGS_1."""
    warnings: list[str] = []
    if dyn_seg.p_filesz == 0:
        return [], [], None, warnings
    if dyn_seg.p_filesz > _MAX_REASONABLE_DYNAMIC_BYTES:
        warnings.append(f"PT_DYNAMIC too large ({dyn_seg.p_filesz} bytes); skipped")
        return [], [], None, warnings

    dyn_bytes = _read_exact(stream, dyn_seg.p_offset, dyn_seg.p_filesz, file_size, "PT_DYNAMIC")
    entry_fmt = f"{endian}iI" if elf_class == ELFCLASS32 else f"{endian}qQ"
    entry_size = struct.calcsize(entry_fmt)

    needed_offsets: list[int] = []
    strtab_vaddr: int | None = None
    strtab_size: int | None = None
    dt_flags_1: int | None = None

    for pos in range(0, len(dyn_bytes) - entry_size + 1, entry_size):
        d_tag, d_val = struct.unpack_from(entry_fmt, dyn_bytes, pos)
        if d_tag == DT_NULL:
            break
        if d_tag == DT_NEEDED:
            needed_offsets.append(d_val)
        elif d_tag == DT_STRTAB:
            strtab_vaddr = d_val
        elif d_tag == DT_STRSZ:
            strtab_size = d_val
        elif d_tag == DT_FLAGS_1:
            dt_flags_1 = d_val

    needed_libs: list[str] = []
    if needed_offsets:
        if strtab_vaddr is not None and strtab_size is not None and 0 < strtab_size <= _MAX_REASONABLE_STRTAB_BYTES:
            strtab_off = _vaddr_to_offset(strtab_vaddr, load_segments, file_size)
            if strtab_off is not None and strtab_off + strtab_size <= file_size:
                strtab = _read_exact(stream, strtab_off, strtab_size, file_size, "DT_STRTAB")
                for off in needed_offsets:
                    name = _read_c_string(strtab, off)
                    needed_libs.append(name if name is not None else f"<strtab+{off}>")
            else:
                warnings.append("DT_STRTAB could not be mapped to file offset")
                needed_libs = [f"<strtab+{off}>" for off in needed_offsets]
        else:
            needed_libs = [f"<strtab+{off}>" for off in needed_offsets]

    return needed_offsets, needed_libs, dt_flags_1, warnings


def parse_elf_stream(stream: BinaryIO, file_size: int, *, path: str | None = None) -> dict[str, Any]:
    """Parse ELF32/ELF64 header, program headers, PT_INTERP, and PT_DYNAMIC."""
    if file_size < 16:
        raise ElfParseError(f"file too small to be ELF ({file_size} bytes)")
    ident = _read_exact(stream, 0, 16, file_size, "ELF e_ident")
    if ident[:4] != ELF_MAGIC:
        raise ElfParseError("invalid ELF magic bytes")

    elf_class = ident[4]
    elf_data = ident[5]
    if elf_class == ELFCLASS32:
        ehdr_size = 52
        bits = 32
    elif elf_class == ELFCLASS64:
        ehdr_size = 64
        bits = 64
    else:
        raise ElfParseError(f"unsupported ELF class: {elf_class}")

    if elf_data == ELFDATA2LSB:
        endian = "<"
        endian_name = "little"
    elif elf_data == ELFDATA2MSB:
        endian = ">"
        endian_name = "big"
    else:
        raise ElfParseError(f"unsupported ELF endianness: {elf_data}")

    ehdr = _read_exact(stream, 0, ehdr_size, file_size, "ELF header")
    if elf_class == ELFCLASS32:
        (
            e_type,
            e_machine,
            _e_version,
            _e_entry,
            e_phoff,
            e_shoff,
            _e_flags,
            _e_ehsize,
            e_phentsize,
            e_phnum,
            _e_shentsize,
            e_shnum,
            _e_shstrndx,
        ) = struct.unpack_from(f"{endian}HHIIIIIHHHHHH", ehdr, 16)
        ph_fmt = f"{endian}IIIIIIII"
        min_phentsize = 32
    else:
        (
            e_type,
            e_machine,
            _e_version,
            _e_entry,
            e_phoff,
            e_shoff,
            _e_flags,
            _e_ehsize,
            e_phentsize,
            e_phnum,
            _e_shentsize,
            e_shnum,
            _e_shstrndx,
        ) = struct.unpack_from(f"{endian}HHIQQQIHHHHHH", ehdr, 16)
        ph_fmt = f"{endian}IIQQQQQQ"
        min_phentsize = 56

    if e_phnum > _MAX_REASONABLE_PHNUM:
        raise ElfParseError(f"program header count exceeds limit: {e_phnum}")
    if e_phnum > 0 and e_phentsize < min_phentsize:
        raise ElfParseError(f"program header entry size too small: {e_phentsize} < {min_phentsize}")

    phdrs: list[ProgramHeader] = []
    if e_phnum > 0:
        table_size = e_phnum * e_phentsize
        table_bytes = _read_exact(stream, e_phoff, table_size, file_size, "program header table")
        for idx in range(e_phnum):
            base = idx * e_phentsize
            if elf_class == ELFCLASS32:
                p_type, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz, p_flags, p_align = (
                    struct.unpack_from(ph_fmt, table_bytes, base)
                )
            else:
                p_type, p_flags, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz, p_align = (
                    struct.unpack_from(ph_fmt, table_bytes, base)
                )
            phdrs.append(
                ProgramHeader(
                    p_type=p_type,
                    p_flags=p_flags,
                    p_offset=p_offset,
                    p_vaddr=p_vaddr,
                    p_paddr=p_paddr,
                    p_filesz=p_filesz,
                    p_memsz=p_memsz,
                    p_align=p_align,
                )
            )

    load_segments = [p for p in phdrs if p.p_type == PT_LOAD]
    interp_segments = [p for p in phdrs if p.p_type == PT_INTERP]
    dyn_segments = [p for p in phdrs if p.p_type == PT_DYNAMIC]
    has_pt_interp = bool(interp_segments)
    has_pt_dynamic = bool(dyn_segments)
    has_pt_tls = any(p.p_type == PT_TLS for p in phdrs)
    has_pt_gnu_relro = any(p.p_type == PT_GNU_RELRO for p in phdrs)

    interpreter: str | None = None
    if interp_segments:
        seg = interp_segments[0]
        if seg.p_filesz > _MAX_REASONABLE_INTERP_LEN:
            raise ElfParseError(f"PT_INTERP too large ({seg.p_filesz} bytes)")
        raw_interp = _read_exact(stream, seg.p_offset, seg.p_filesz, file_size, "PT_INTERP")
        interpreter = raw_interp.rstrip(b"\x00").decode("utf-8", errors="replace")

    needed_offsets: list[int] = []
    needed_libs: list[str] = []
    dt_flags_1: int | None = None
    parse_warnings: list[str] = []
    if dyn_segments:
        needed_offsets, needed_libs, dt_flags_1, dyn_warnings = _parse_dynamic_section(
            stream,
            dyn_segments[0],
            load_segments,
            elf_class=elf_class,
            endian=endian,
            file_size=file_size,
        )
        parse_warnings.extend(dyn_warnings)

    has_df_1_pie: bool | None = (
        bool(dt_flags_1 & DF_1_PIE) if dt_flags_1 is not None else None
    )

    info: dict[str, Any] = {
        "path": path,
        "file_size_bytes": file_size,
        "elf_class": bits,
        "endianness": endian_name,
        "e_type": e_type,
        "e_type_name": E_TYPE_NAMES.get(e_type, f"0x{e_type:x}"),
        "e_machine": e_machine,
        "e_machine_name": E_MACHINE_NAMES.get(e_machine, f"0x{e_machine:x}"),
        "e_phnum": e_phnum,
        "e_shnum": e_shnum,
        "e_shoff": e_shoff,
        "has_pt_interp": has_pt_interp,
        "interpreter": interpreter,
        "has_pt_dynamic": has_pt_dynamic,
        "has_pt_tls": has_pt_tls,
        "has_pt_gnu_relro": has_pt_gnu_relro,
        "pt_load_count": len(load_segments),
        "pt_load_filesz": sum(s.p_filesz for s in load_segments),
        "pt_load_memsz": sum(s.p_memsz for s in load_segments),
        "dt_needed_count": len(needed_offsets),
        "needed_libs": needed_libs,
        "dt_flags_1": dt_flags_1,
        "has_df_1_pie": has_df_1_pie,
        "parse_warnings": parse_warnings,
    }
    info["detected_mode"] = classify_linking_mode(info)
    return info


def parse_elf_bytes(data: bytes, *, path: str | None = None) -> dict[str, Any]:
    """Parse an ELF binary held in memory."""
    return parse_elf_stream(io.BytesIO(data), len(data), path=path)


def parse_elf_file(path: str | Path) -> dict[str, Any]:
    """Parse an ELF binary from disk without reading the whole file into RAM."""
    target = Path(path)
    file_size = target.stat().st_size
    with target.open("rb") as stream:
        return parse_elf_stream(stream, file_size, path=str(target))


def classify_linking_mode(info: Mapping[str, Any]) -> str:
    """Classify an ELF binary's linking mode from its parsed headers."""
    e_type = info.get("e_type")
    has_pt_interp = bool(info.get("has_pt_interp"))
    if e_type == ET_DYN:
        return "dynamic-pie" if has_pt_interp else "static-pie"
    if e_type == ET_EXEC:
        return "dynamic-exec" if has_pt_interp else "static"
    return "unknown"


def verify_linking_mode(
    info: Mapping[str, Any],
    expected_mode: str,
) -> dict[str, Any]:
    """Verify parsed ELF info matches the expected linking mode.

    Supported expected_mode values:
      - static-pie:   requires ET_DYN, no PT_INTERP, and 0 DT_NEEDED entries
      - dynamic:      requires PT_INTERP (ET_DYN or ET_EXEC)
      - dynamic-pie:  requires ET_DYN and PT_INTERP
      - dynamic-exec: requires ET_EXEC and PT_INTERP
      - static:       requires ET_EXEC and no PT_INTERP
      - any:          accepts any parsed ELF
    """
    mode = expected_mode.strip().lower()
    if mode not in VALID_EXPECTED_MODES:
        raise ValueError(
            f"unsupported expected linking mode {expected_mode!r}; "
            f"choose from {', '.join(VALID_EXPECTED_MODES)}"
        )

    errors: list[str] = []
    warnings: list[str] = list(info.get("parse_warnings") or [])
    e_type = info.get("e_type")
    e_type_name = info.get("e_type_name")
    has_pt_interp = bool(info.get("has_pt_interp"))
    dt_needed_count = int(info.get("dt_needed_count") or 0)
    has_df_1_pie = info.get("has_df_1_pie")
    detected = str(info.get("detected_mode") or classify_linking_mode(info))

    if mode == "static-pie":
        if e_type != ET_DYN:
            errors.append(f"expected ET_DYN for static-pie, got {e_type_name}")
        if has_pt_interp:
            interp = info.get("interpreter") or "<present>"
            errors.append(f"expected no PT_INTERP for static-pie, found {interp!r}")
        if dt_needed_count > 0:
            libs = ", ".join(info.get("needed_libs") or [])
            errors.append(
                f"expected 0 DT_NEEDED entries for static-pie, found {dt_needed_count} ({libs})"
            )
        if has_df_1_pie is False:
            warnings.append("DT_FLAGS_1 is present without DF_1_PIE bit set")
    elif mode == "dynamic":
        if not has_pt_interp:
            errors.append("expected PT_INTERP for dynamic binary, but none found")
    elif mode == "dynamic-pie":
        if e_type != ET_DYN:
            errors.append(f"expected ET_DYN for dynamic-pie, got {e_type_name}")
        if not has_pt_interp:
            errors.append("expected PT_INTERP for dynamic-pie, but none found")
    elif mode == "dynamic-exec":
        if e_type != ET_EXEC:
            errors.append(f"expected ET_EXEC for dynamic-exec, got {e_type_name}")
        if not has_pt_interp:
            errors.append("expected PT_INTERP for dynamic-exec, but none found")
    elif mode == "static":
        if e_type != ET_EXEC:
            errors.append(f"expected ET_EXEC for static binary, got {e_type_name}")
        if has_pt_interp:
            interp = info.get("interpreter") or "<present>"
            errors.append(f"expected no PT_INTERP for static binary, found {interp!r}")
        if dt_needed_count > 0:
            errors.append(f"expected 0 DT_NEEDED entries for static binary, found {dt_needed_count}")

    return {
        "ok": not errors,
        "expected": mode,
        "detected": detected,
        "path": info.get("path"),
        "file_size_bytes": info.get("file_size_bytes"),
        "elf_class": info.get("elf_class"),
        "e_type": e_type,
        "e_type_name": e_type_name,
        "e_machine_name": info.get("e_machine_name"),
        "has_pt_interp": has_pt_interp,
        "interpreter": info.get("interpreter"),
        "has_pt_dynamic": bool(info.get("has_pt_dynamic")),
        "has_pt_tls": bool(info.get("has_pt_tls")),
        "has_pt_gnu_relro": bool(info.get("has_pt_gnu_relro")),
        "pt_load_count": info.get("pt_load_count"),
        "pt_load_filesz": info.get("pt_load_filesz"),
        "pt_load_memsz": info.get("pt_load_memsz"),
        "dt_needed_count": dt_needed_count,
        "needed_libs": list(info.get("needed_libs") or []),
        "has_df_1_pie": has_df_1_pie,
        "errors": errors,
        "warnings": warnings,
    }


def parse_size_a_text(text: str) -> dict[str, Any]:
    """Parse `size -A` output into section byte counts."""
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


def read_section_sizes(binary: str | Path, size_binary: str | None = None) -> dict[str, Any] | None:
    """Run `size -A` on binary if available, returning parsed section sizes."""
    tool = size_binary or shutil.which("size")
    if not tool:
        return None
    try:
        result = subprocess.run(
            [tool, "-A", str(binary)],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return None
    if result.returncode != 0:
        return None
    parsed = parse_size_a_text(result.stdout)
    return parsed if parsed["sections"] or parsed["total_bytes"] is not None else None


@functools.lru_cache(maxsize=1)
def detect_gnu_time() -> str | None:
    """Return path to GNU time on Linux, or None when unavailable."""
    if sys.platform != "linux":
        return None
    candidate = shutil.which("/usr/bin/time") or shutil.which("time")
    if not candidate:
        return None
    try:
        version = subprocess.run(
            [candidate, "--version"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return None
    version_text = f"{version.stdout}\n{version.stderr}".casefold()
    return candidate if version.returncode == 0 and "gnu time" in version_text else None


def run_once(command: Sequence[str]) -> tuple[float, float | None, int, str]:
    """Run one fresh child process and return (elapsed_ms, peak_rss_kb, rc, stderr).

    Wall-clock timing uses direct subprocess execution without GNU time wrapper
    overhead. Peak RSS is collected on a separate untimed child invocation via
    GNU `time -f %M` when available on Linux.
    """
    time_binary = detect_gnu_time()
    cmd = list(command)
    with tempfile.TemporaryFile() as stderr:
        started_ns = time.perf_counter_ns()
        result = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=stderr, check=False)
        elapsed_ms = (time.perf_counter_ns() - started_ns) / 1_000_000.0
        rss_kb: float | None = None
        if time_binary and result.returncode == 0:
            rss_path: str | None = None
            try:
                with tempfile.NamedTemporaryFile(prefix="static-pie-rss-", delete=False) as tmp:
                    rss_path = tmp.name
                measured = subprocess.run(
                    [time_binary, "-f", "%M", "-o", rss_path, *cmd],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    check=False,
                )
                if measured.returncode == 0:
                    lines = Path(rss_path).read_text(encoding="utf-8").strip().splitlines()
                    if lines:
                        rss_kb = float(lines[-1])
            except (OSError, ValueError, IndexError):
                rss_kb = None
            finally:
                if rss_path:
                    Path(rss_path).unlink(missing_ok=True)
        stderr.seek(0)
        message = stderr.read().decode("utf-8", errors="replace").strip()
    return elapsed_ms, rss_kb, result.returncode, message


def percentile(values: Sequence[float], fraction: float) -> float:
    """Return the nearest-rank percentile for a non-empty sequence."""
    if not values:
        raise ValueError("percentile requires at least one sample")
    ordered = sorted(values)
    index = min(len(ordered) - 1, max(0, round(fraction * (len(ordered) - 1))))
    return float(ordered[index])


def summarize_samples(
    samples_ms: Sequence[float],
    rss_kb_samples: Sequence[float] = (),
) -> dict[str, Any]:
    """Summarize wall-clock millisecond samples and optional peak RSS KiB."""
    if not samples_ms:
        raise ValueError("samples_ms must be non-empty")
    vals = [float(v) for v in samples_ms]
    rss_vals = [float(v) for v in rss_kb_samples]
    return {
        "runs": len(vals),
        "median_ms": statistics.median(vals),
        "mean_ms": statistics.fmean(vals),
        "min_ms": min(vals),
        "max_ms": max(vals),
        "p95_ms": percentile(vals, 0.95),
        "stdev_ms": statistics.stdev(vals) if len(vals) >= 2 else 0.0,
        "samples_ms": vals,
        "rss_kb_median": statistics.median(rss_vals) if rss_vals else None,
        "rss_kb_max": max(rss_vals) if rss_vals else None,
        "rss_kb_samples": rss_vals,
    }


def run_interleaved_benchmark(
    binaries: Mapping[str, str | Path],
    args: Sequence[str],
    *,
    runs: int = DEFAULT_RUNS,
    warmup: int = DEFAULT_WARMUP,
    runner: RunnerFn = run_once,
) -> dict[str, dict[str, Any]]:
    """Measure two or more binaries in balanced rotated order to reduce drift.

    For two binaries (A, B), executes AB on even iterations and BA on odd
    iterations. For N binaries, rotates the starting index by iteration % N.
    """
    if runs < 1:
        raise ValueError("runs must be at least 1")
    if warmup < 0:
        raise ValueError("warmup must not be negative")
    labels = list(binaries.keys())
    if not labels:
        raise ValueError("binaries must be non-empty")

    samples: dict[str, list[float]] = {label: [] for label in labels}
    rss_samples: dict[str, list[float]] = {label: [] for label in labels}

    def execute_round(index: int, measured: bool) -> None:
        shift = index % len(labels)
        order = labels[shift:] + labels[:shift]
        for label in order:
            cmd = [str(binaries[label]), *args]
            elapsed_ms, rss_kb, rc, message = runner(cmd)
            if rc != 0:
                raise RuntimeError(f"{label} exited {rc} for {cmd!r}: {message}")
            if measured:
                samples[label].append(float(elapsed_ms))
                if rss_kb is not None:
                    rss_samples[label].append(float(rss_kb))

    for idx in range(warmup):
        execute_round(idx, measured=False)
    for idx in range(runs):
        execute_round(idx, measured=True)

    return {
        label: summarize_samples(samples[label], rss_samples[label])
        for label in labels
    }


def compare_metrics(
    baseline_summary: Mapping[str, Any],
    candidate_summary: Mapping[str, Any],
    *,
    baseline_size_bytes: int | None = None,
    candidate_size_bytes: int | None = None,
) -> dict[str, Any]:
    """Compute candidate-vs-baseline deltas for latency, RSS, and binary size."""
    b_med = float(baseline_summary["median_ms"])
    c_med = float(candidate_summary["median_ms"])
    wall_delta_ms = c_med - b_med
    wall_delta_pct = (wall_delta_ms / b_med * 100.0) if b_med > 0 else None
    speedup_pct = ((b_med - c_med) / b_med * 100.0) if b_med > 0 else None

    b_samples = list(baseline_summary.get("samples_ms") or [])
    c_samples = list(candidate_summary.get("samples_ms") or [])
    paired_deltas: list[float] = []
    if len(b_samples) == len(c_samples) and b_samples:
        paired_deltas = [
            (new - old) / old * 100.0
            for old, new in zip(b_samples, c_samples)
            if old > 0
        ]
    paired_delta_pct_median = statistics.median(paired_deltas) if paired_deltas else None

    b_rss = baseline_summary.get("rss_kb_median")
    c_rss = candidate_summary.get("rss_kb_median")
    rss_delta_kb = (float(c_rss) - float(b_rss)) if (b_rss is not None and c_rss is not None) else None
    rss_delta_pct = (
        (rss_delta_kb / float(b_rss) * 100.0)
        if (rss_delta_kb is not None and float(b_rss) > 0)
        else None
    )

    size_delta_bytes: int | None = None
    size_delta_pct: float | None = None
    if baseline_size_bytes is not None and candidate_size_bytes is not None:
        size_delta_bytes = int(candidate_size_bytes) - int(baseline_size_bytes)
        if baseline_size_bytes > 0:
            size_delta_pct = size_delta_bytes / baseline_size_bytes * 100.0

    return {
        "baseline_median_ms": b_med,
        "candidate_median_ms": c_med,
        "baseline_p95_ms": baseline_summary.get("p95_ms"),
        "candidate_p95_ms": candidate_summary.get("p95_ms"),
        "wall_delta_ms": wall_delta_ms,
        "wall_delta_pct": wall_delta_pct,
        "speedup_pct": speedup_pct,
        "paired_delta_pct_median": paired_delta_pct_median,
        "paired_deltas_pct": paired_deltas,
        "baseline_rss_kb_median": b_rss,
        "candidate_rss_kb_median": c_rss,
        "baseline_rss_kb_max": baseline_summary.get("rss_kb_max"),
        "candidate_rss_kb_max": candidate_summary.get("rss_kb_max"),
        "rss_delta_kb": rss_delta_kb,
        "rss_delta_pct": rss_delta_pct,
        "baseline_size_bytes": baseline_size_bytes,
        "candidate_size_bytes": candidate_size_bytes,
        "size_delta_bytes": size_delta_bytes,
        "size_delta_pct": size_delta_pct,
    }


def evaluate_gates(
    elf_results: Mapping[str, Mapping[str, Any]],
    comparisons: Mapping[str, Mapping[str, Any]],
    *,
    baseline_size_bytes: int | None = None,
    candidate_size_bytes: int | None = None,
    min_speedup_pct: float | None = None,
    max_wall_regression_pct: float | None = None,
    max_size_growth_pct: float | None = None,
    max_rss_growth_pct: float | None = None,
) -> dict[str, Any]:
    """Evaluate ELF verification invariants and optional perf/size/RSS gates."""
    elf_ok = all(bool(result.get("ok")) for result in elf_results.values())
    checks: list[dict[str, Any]] = []
    failed_checks: list[str] = []

    checks.append(
        {
            "name": "elf_verification",
            "passed": elf_ok,
            "detail": (
                "all binaries matched expected ELF linking modes"
                if elf_ok
                else "; ".join(
                    f"{label}: {', '.join(res.get('errors') or ['failed'])}"
                    for label, res in elf_results.items()
                    if not res.get("ok")
                )
            ),
        }
    )
    if not elf_ok:
        failed_checks.append("elf_verification")

    has_perf_threshold = any(
        val is not None
        for val in (min_speedup_pct, max_wall_regression_pct, max_size_growth_pct, max_rss_growth_pct)
    )

    if max_size_growth_pct is not None and baseline_size_bytes and candidate_size_bytes is not None:
        growth_pct = (candidate_size_bytes - baseline_size_bytes) / baseline_size_bytes * 100.0
        passed = growth_pct <= max_size_growth_pct
        checks.append(
            {
                "name": "size_growth",
                "passed": passed,
                "actual": growth_pct,
                "threshold": max_size_growth_pct,
                "detail": f"size delta {growth_pct:+.2f}% vs max {max_size_growth_pct:+.2f}%",
            }
        )
        if not passed:
            failed_checks.append("size_growth")

    for workload, comp in comparisons.items():
        speedup = comp.get("speedup_pct")
        wall_delta = comp.get("wall_delta_pct")
        rss_delta = comp.get("rss_delta_pct")

        if min_speedup_pct is not None and speedup is not None:
            passed = speedup >= min_speedup_pct
            name = f"min_speedup:{workload}"
            checks.append(
                {
                    "name": name,
                    "passed": passed,
                    "actual": speedup,
                    "threshold": min_speedup_pct,
                    "detail": f"speedup {speedup:+.2f}% vs min {min_speedup_pct:+.2f}%",
                }
            )
            if not passed:
                failed_checks.append(name)

        if max_wall_regression_pct is not None and wall_delta is not None:
            passed = wall_delta <= max_wall_regression_pct
            name = f"max_wall_regression:{workload}"
            checks.append(
                {
                    "name": name,
                    "passed": passed,
                    "actual": wall_delta,
                    "threshold": max_wall_regression_pct,
                    "detail": f"wall delta {wall_delta:+.2f}% vs max {max_wall_regression_pct:+.2f}%",
                }
            )
            if not passed:
                failed_checks.append(name)

        if max_rss_growth_pct is not None and rss_delta is not None:
            passed = rss_delta <= max_rss_growth_pct
            name = f"max_rss_growth:{workload}"
            checks.append(
                {
                    "name": name,
                    "passed": passed,
                    "actual": rss_delta,
                    "threshold": max_rss_growth_pct,
                    "detail": f"RSS delta {rss_delta:+.2f}% vs max {max_rss_growth_pct:+.2f}%",
                }
            )
            if not passed:
                failed_checks.append(name)

    if not elf_ok:
        decision = "verification-failed"
    elif failed_checks:
        decision = "reject"
    elif has_perf_threshold:
        decision = "adopt"
    else:
        decision = "informational"

    return {
        "passed": not failed_checks,
        "decision": decision,
        "elf_ok": elf_ok,
        "has_perf_threshold": has_perf_threshold,
        "checks": checks,
        "failed_checks": failed_checks,
    }


def parse_workload_spec(spec: str) -> Workload:
    """Parse a CLI `--workload NAME=arg1 arg2` specification."""
    if "=" not in spec:
        raise ValueError(f"workload must be NAME=ARGS, got {spec!r}")
    name, raw_args = spec.split("=", 1)
    name = name.strip()
    if not name:
        raise ValueError(f"workload name cannot be empty in {spec!r}")
    parts = tuple(raw_args.split())
    if not parts:
        raise ValueError(f"workload {name!r} must include at least one argument")
    return Workload(name=name, args=parts)


def _fmt_bytes(value: int | None) -> str:
    if value is None:
        return "n/a"
    return f"{value:,} B ({value / (1024 * 1024):.2f} MiB)"


def _fmt_ms(value: float | None) -> str:
    if value is None:
        return "n/a"
    return f"{value:.3f} ms"


def _fmt_pct(value: float | None) -> str:
    if value is None:
        return "n/a"
    return f"{value:+.2f}%"


def _fmt_kb(value: float | None) -> str:
    if value is None:
        return "n/a"
    return f"{value:.0f} KiB"


def format_markdown_report(report: Mapping[str, Any]) -> str:
    """Render a benchmark report as concise GitHub-flavored Markdown."""
    lines: list[str] = []
    status = report.get("status", "unknown")
    decision = report.get("decision", "unknown")
    base_label = report.get("baseline_label", DEFAULT_DYNAMIC_LABEL)
    cand_label = report.get("candidate_label", DEFAULT_STATIC_PIE_LABEL)

    lines.append(f"## Static-PIE vs Dynamic-glibc Cold-Start Report ({cand_label} vs {base_label})")
    lines.append("")
    lines.append(f"- **Status:** `{status}`")
    lines.append(f"- **Decision:** `{decision}`")
    if report.get("measurement_mode"):
        lines.append(f"- **Measurement mode:** `{report['measurement_mode']}`")
    if report.get("recommended_rustflags"):
        lines.append(f"- **Static-PIE RUSTFLAGS:** `{report['recommended_rustflags']}`")

    elf_results = report.get("elf_verification") or {}
    if elf_results:
        lines.append("")
        lines.append("### ELF Verification")
        lines.append("")
        lines.append("| Binary | Expected | Detected | e_type | PT_INTERP | DT_NEEDED | OK |")
        lines.append("| --- | --- | --- | --- | --- | --- | --- |")
        for label, res in elf_results.items():
            interp = res.get("interpreter") or ("yes" if res.get("has_pt_interp") else "none")
            ok_str = "pass" if res.get("ok") else "FAIL"
            lines.append(
                f"| `{label}` | `{res.get('expected', 'n/a')}` | `{res.get('detected', 'n/a')}` "
                f"| `{res.get('e_type_name', 'n/a')}` | `{interp}` | {res.get('dt_needed_count', 0)} | {ok_str} |"
            )
            for err in res.get("errors") or []:
                lines.append(f"  - Error ({label}): {err}")
            for warn in res.get("warnings") or []:
                lines.append(f"  - Warning ({label}): {warn}")

    sizes = report.get("sizes") or {}
    if sizes:
        lines.append("")
        lines.append("### Binary Size & Sections")
        lines.append("")
        lines.append("| Binary | File Size | PT_LOAD filesz | .text | .rodata | .data | .bss |")
        lines.append("| --- | --- | --- | --- | --- | --- | --- |")
        for label, entry in sizes.items():
            sec = entry.get("sections") or {}
            lines.append(
                f"| `{label}` | {_fmt_bytes(entry.get('file_size_bytes'))} "
                f"| {_fmt_bytes(entry.get('pt_load_filesz'))} "
                f"| {_fmt_bytes(sec.get('text_bytes'))} "
                f"| {_fmt_bytes(sec.get('rodata_bytes'))} "
                f"| {_fmt_bytes(sec.get('data_bytes'))} "
                f"| {_fmt_bytes(sec.get('bss_bytes'))} |"
            )

    comparisons = report.get("comparisons") or {}
    if comparisons:
        lines.append("")
        lines.append(f"### Cold-Start Timing & RSS ({cand_label} vs {base_label})")
        lines.append("")
        lines.append(
            f"| Workload | {base_label} median (p95) | {cand_label} median (p95) "
            f"| Delta (ms) | Delta (%) | Paired (%) | {base_label} RSS | {cand_label} RSS | RSS delta | Size delta |"
        )
        lines.append("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |")
        for workload, comp in comparisons.items():
            lines.append(
                f"| `{workload}` "
                f"| {_fmt_ms(comp.get('baseline_median_ms'))} ({_fmt_ms(comp.get('baseline_p95_ms'))}) "
                f"| {_fmt_ms(comp.get('candidate_median_ms'))} ({_fmt_ms(comp.get('candidate_p95_ms'))}) "
                f"| {comp['wall_delta_ms']:+.3f} ms "
                f"| {_fmt_pct(comp.get('wall_delta_pct'))} "
                f"| {_fmt_pct(comp.get('paired_delta_pct_median'))} "
                f"| {_fmt_kb(comp.get('baseline_rss_kb_median'))} "
                f"| {_fmt_kb(comp.get('candidate_rss_kb_median'))} "
                f"| {_fmt_pct(comp.get('rss_delta_pct'))} "
                f"| {_fmt_pct(comp.get('size_delta_pct'))} |"
            )

    gates = report.get("gates") or {}
    checks = gates.get("checks") or []
    if checks:
        lines.append("")
        lines.append("### Gate Checks")
        lines.append("")
        for check in checks:
            mark = "PASS" if check.get("passed") else "FAIL"
            lines.append(f"- **{mark}** `{check.get('name')}`: {check.get('detail')}")

    plan = report.get("plan")
    if isinstance(plan, Mapping):
        lines.append("")
        lines.append("### Dry-Run Plan")
        lines.append("")
        for step in plan.get("steps") or []:
            lines.append(f"- {step}")

    notes = report.get("notes") or []
    if notes:
        lines.append("")
        lines.append("### Notes")
        lines.append("")
        for note in notes:
            lines.append(f"- {note}")

    return "\n".join(lines) + "\n"


def _write_outputs(
    report: Mapping[str, Any],
    *,
    json_out: Path | None,
    markdown_out: Path | None,
    stdout_format: str,
) -> None:
    markdown_text = format_markdown_report(report)
    json_text = json.dumps(report, indent=2, sort_keys=False) + "\n"
    if json_out is not None:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        json_out.write_text(json_text, encoding="utf-8")
    if markdown_out is not None:
        markdown_out.parent.mkdir(parents=True, exist_ok=True)
        markdown_out.write_text(markdown_text, encoding="utf-8")
    if stdout_format == "json":
        sys.stdout.write(json_text)
    else:
        sys.stdout.write(markdown_text)


def _base_report(
    *,
    status: str,
    decision: str,
    baseline_label: str,
    candidate_label: str,
    runs: int,
    warmup: int,
) -> dict[str, Any]:
    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "platform": {
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
            "python": platform.python_version(),
        },
        "status": status,
        "decision": decision,
        "baseline_label": baseline_label,
        "candidate_label": candidate_label,
        "recommended_rustflags": DEFAULT_STATIC_PIE_RUSTFLAGS,
        "measurement_mode": "fresh_exec_warm_cache",
        "config": {
            "runs": runs,
            "warmup": warmup,
        },
        "elf_verification": {},
        "sizes": {},
        "workloads": {},
        "comparisons": {},
        "gates": {},
        "notes": [],
    }


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Verify and benchmark static-PIE vs dynamic-glibc Execute binaries."
    )
    parser.add_argument("--dynamic", type=Path, help="Path to dynamic-glibc baseline binary.")
    parser.add_argument("--static-pie", type=Path, help="Path to static-PIE candidate binary.")
    parser.add_argument("--musl", type=Path, help="Optional path to musl binary for reference comparison.")
    parser.add_argument("--dynamic-label", default=DEFAULT_DYNAMIC_LABEL)
    parser.add_argument("--static-pie-label", default=DEFAULT_STATIC_PIE_LABEL)
    parser.add_argument("--musl-label", default=DEFAULT_MUSL_LABEL)
    parser.add_argument(
        "--workload",
        action="append",
        default=[],
        help="Repeatable workload spec formatted as NAME='arg1 arg2'. Defaults to version (and startup when --manifest-dir exists).",
    )
    parser.add_argument(
        "--manifest-dir",
        type=Path,
        default=None,
        help="Optional manifest directory to enable the noop `startup` workload.",
    )
    parser.add_argument("--runs", type=int, default=DEFAULT_RUNS, help="Measured interleaved runs per workload.")
    parser.add_argument("--warmup", type=int, default=DEFAULT_WARMUP, help="Unmeasured warmup rounds per workload.")
    parser.add_argument("--min-speedup-pct", type=float, default=None, help="Require at least this cold-start speedup percent.")
    parser.add_argument(
        "--max-wall-regression-pct",
        type=float,
        default=None,
        help="Maximum allowed cold-start wall-time regression percent.",
    )
    parser.add_argument(
        "--max-size-growth-pct",
        type=float,
        default=None,
        help="Maximum allowed binary size growth percent.",
    )
    parser.add_argument(
        "--max-rss-growth-pct",
        type=float,
        default=None,
        help="Maximum allowed peak RSS growth percent.",
    )
    parser.add_argument(
        "--elf-only",
        action="store_true",
        help="Only verify ELF headers and binary sizes; do not execute binaries.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Validate arguments and emit execution plan without running binaries.",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Exit non-zero when ELF verification or any configured threshold gate fails.",
    )
    parser.add_argument(
        "--allow-missing-binaries",
        action="store_true",
        help="Emit a skipped report and exit 0 if requested binaries do not exist.",
    )
    parser.add_argument("--json-out", type=Path, default=None, help="Write structured JSON report to PATH.")
    parser.add_argument(
        "--markdown-out",
        "--summary-out",
        dest="markdown_out",
        type=Path,
        default=None,
        help="Write Markdown report (e.g. $GITHUB_STEP_SUMMARY) to PATH.",
    )
    parser.add_argument(
        "--format",
        choices=("markdown", "json"),
        default="markdown",
        help="Stdout report format (default: markdown).",
    )
    return parser


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: RunnerFn = run_once,
) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)

    if args.runs < 1 or args.warmup < 0:
        print("error: --runs must be >= 1 and --warmup must be >= 0", file=sys.stderr)
        return 2

    try:
        workloads = [parse_workload_spec(spec) for spec in args.workload]
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    if not workloads:
        workloads = [Workload(name="version", args=("--version",), description="process startup floor")]

    binary_specs: list[tuple[str, Path | None, str]] = [
        (args.dynamic_label, args.dynamic, "dynamic"),
        (args.static_pie_label, args.static_pie, "static-pie"),
    ]
    if args.musl is not None:
        binary_specs.append((args.musl_label, args.musl, "any"))

    if args.dry_run:
        report = _base_report(
            status="dry-run",
            decision="dry-run",
            baseline_label=args.dynamic_label,
            candidate_label=args.static_pie_label,
            runs=args.runs,
            warmup=args.warmup,
        )
        steps: list[str] = []
        for label, path, expected in binary_specs:
            path_text = str(path) if path is not None else "<unset>"
            steps.append(f"Verify ELF linking mode of `{label}` (`{path_text}`) as `{expected}`")
            steps.append(f"Record file size and optional `size -A` sections for `{label}`")
        if not args.elf_only:
            for wl in workloads:
                steps.append(
                    f"Run interleaved workload `{wl.name}` (`{' '.join(wl.args)}`) "
                    f"for {args.warmup} warmup + {args.runs} measured rounds"
                )
            if args.manifest_dir is not None:
                steps.append(
                    f"Run interleaved noop `startup` workload with `--manifest-dir {args.manifest_dir}`"
                )
        steps.append("Emit JSON and Markdown comparison report")
        report["plan"] = {
            "binaries": [
                {"label": label, "path": str(path) if path is not None else None, "expected_mode": expected}
                for label, path, expected in binary_specs
            ],
            "workloads": [
                {"name": wl.name, "args": list(wl.args)} for wl in workloads
            ],
            "manifest_dir": str(args.manifest_dir) if args.manifest_dir is not None else None,
            "elf_only": bool(args.elf_only),
            "check": bool(args.check),
            "steps": steps,
        }
        report["notes"].append("Dry run completed; no binaries were executed.")
        _write_outputs(report, json_out=args.json_out, markdown_out=args.markdown_out, stdout_format=args.format)
        return 0

    missing: list[str] = []
    for label, path, _ in binary_specs:
        if path is None:
            missing.append(f"{label} (argument not provided)")
        elif not path.is_file():
            missing.append(f"{label} ({path})")

    if missing:
        report = _base_report(
            status="skipped" if args.allow_missing_binaries else "failed",
            decision="skipped" if args.allow_missing_binaries else "missing-binaries",
            baseline_label=args.dynamic_label,
            candidate_label=args.static_pie_label,
            runs=args.runs,
            warmup=args.warmup,
        )
        report["notes"].append("Missing required binaries: " + ", ".join(missing))
        _write_outputs(report, json_out=args.json_out, markdown_out=args.markdown_out, stdout_format=args.format)
        return 0 if args.allow_missing_binaries else 1

    # All paths are present and files.
    resolved_binaries: dict[str, Path] = {
        label: path for label, path, _ in binary_specs if path is not None
    }
    elf_results: dict[str, dict[str, Any]] = {}
    sizes: dict[str, dict[str, Any]] = {}

    for label, path, expected in binary_specs:
        assert path is not None
        try:
            elf_info = parse_elf_file(path)
            elf_res = verify_linking_mode(elf_info, expected)
            if args.musl is not None and label == args.musl_label and elf_info.get("has_pt_interp"):
                elf_res["warnings"].append("musl binary has PT_INTERP (dynamically linked)")
        except ElfParseError as exc:
            elf_info = None
            elf_res = {
                "ok": False,
                "expected": expected,
                "detected": "invalid",
                "path": str(path),
                "file_size_bytes": path.stat().st_size,
                "e_type_name": "invalid",
                "has_pt_interp": False,
                "interpreter": None,
                "dt_needed_count": 0,
                "errors": [str(exc)],
                "warnings": [],
            }
        elf_results[label] = elf_res
        sections = read_section_sizes(path)
        sizes[label] = {
            "path": str(path),
            "file_size_bytes": path.stat().st_size,
            "pt_load_filesz": elf_info.get("pt_load_filesz") if elf_info else None,
            "pt_load_memsz": elf_info.get("pt_load_memsz") if elf_info else None,
            "sections": sections,
        }

    report = _base_report(
        status="ok",
        decision="informational",
        baseline_label=args.dynamic_label,
        candidate_label=args.static_pie_label,
        runs=args.runs,
        warmup=args.warmup,
    )
    report["elf_verification"] = elf_results
    report["sizes"] = sizes

    base_size = sizes[args.dynamic_label]["file_size_bytes"]
    cand_size = sizes[args.static_pie_label]["file_size_bytes"]

    workloads_out: dict[str, Any] = {}
    comparisons_out: dict[str, Any] = {}

    if not args.elf_only:
        with tempfile.TemporaryDirectory(prefix="static-pie-bench-") as tmp_dir:
            active_workloads = list(workloads)
            if args.manifest_dir is not None:
                if args.manifest_dir.is_dir():
                    noop_prog = Path(tmp_dir) / "noop.program"
                    noop_prog.write_text(DEFAULT_NOOP_PROGRAM, encoding="utf-8")
                    active_workloads.append(
                        Workload(
                            name="startup",
                            args=("run", str(noop_prog), "--manifest-dir", str(args.manifest_dir)),
                            description="noop execute run startup",
                        )
                    )
                else:
                    report["notes"].append(f"manifest dir {args.manifest_dir} not found; skipped startup workload")

            for wl in active_workloads:
                try:
                    results_by_label = run_interleaved_benchmark(
                        resolved_binaries,
                        wl.args,
                        runs=args.runs,
                        warmup=args.warmup,
                        runner=runner,
                    )
                except RuntimeError as exc:
                    report["status"] = "failed"
                    report["decision"] = "benchmark-failed"
                    report["notes"].append(str(exc))
                    _write_outputs(
                        report,
                        json_out=args.json_out,
                        markdown_out=args.markdown_out,
                        stdout_format=args.format,
                    )
                    return 1

                workloads_out[wl.name] = {
                    "args": list(wl.args),
                    "description": wl.description,
                    "results": results_by_label,
                }
                comparisons_out[wl.name] = compare_metrics(
                    results_by_label[args.dynamic_label],
                    results_by_label[args.static_pie_label],
                    baseline_size_bytes=base_size,
                    candidate_size_bytes=cand_size,
                )

    report["workloads"] = workloads_out
    report["comparisons"] = comparisons_out

    if args.elf_only:
        report["notes"].append("ELF-only mode: skipped cold-start execution timing.")

    gates = evaluate_gates(
        elf_results,
        comparisons_out,
        baseline_size_bytes=base_size,
        candidate_size_bytes=cand_size,
        min_speedup_pct=args.min_speedup_pct,
        max_wall_regression_pct=args.max_wall_regression_pct,
        max_size_growth_pct=args.max_size_growth_pct,
        max_rss_growth_pct=args.max_rss_growth_pct,
    )
    report["gates"] = gates
    report["decision"] = gates["decision"]
    if not gates["passed"] and args.check:
        report["status"] = "failed"

    _write_outputs(report, json_out=args.json_out, markdown_out=args.markdown_out, stdout_format=args.format)
    if args.check and not gates["passed"]:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
