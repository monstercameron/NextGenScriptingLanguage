#!/usr/bin/env python3
"""Unit tests for issue #267 (static-PIE vs dynamic-glibc cold-start benchmark)."""

from __future__ import annotations

import contextlib
import io
import json
import pathlib
import re
import stat
import struct
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORKFLOW_PATH = ROOT / ".github" / "workflows" / "codegen-experiments.yml"
TOOL_PATH = ROOT / "tools" / "static_pie_bench.py"

sys.path.insert(0, str(ROOT / "tools"))
import static_pie_bench  # noqa: E402

PINNED_ACTION_RE = re.compile(
    r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)?@[0-9a-f]{40}$"
)
EXPECTED_ACTION_SHAS = {
    "actions/checkout": "3d3c42e5aac5ba805825da76410c181273ba90b1",
    "dtolnay/rust-toolchain": "686976e191b89faba57d3206551f0f330d8cb249",
    "Swatinem/rust-cache": "d1527c8f67ef9af357290475d4af4b0fab8f12e0",
    "actions/upload-artifact": "cf430e030ddbb5b0abf93d22962f4752f3646cd9",
}


def _build_synthetic_elf(
    *,
    elf_class: int = static_pie_bench.ELFCLASS64,
    endian: str = "<",
    e_type: int = static_pie_bench.ET_DYN,
    e_machine: int = 62,
    interp: str | None = None,
    needed_libs: tuple[str, ...] = (),
    dt_flags_1: int | None = None,
    include_empty_dynamic: bool = False,
    load_memsz: int = 0x2000,
    trailing_pad: int = 64,
) -> bytes:
    """Construct a minimal valid ELF32 or ELF64 byte image for testing."""
    data_byte = static_pie_bench.ELFDATA2LSB if endian == "<" else static_pie_bench.ELFDATA2MSB
    ident = static_pie_bench.ELF_MAGIC + bytes([elf_class, data_byte, 1, 0]) + b"\x00" * 8

    is_32 = elf_class == static_pie_bench.ELFCLASS32
    ehdr_size = 52 if is_32 else 64
    phent_size = 32 if is_32 else 56

    has_dynamic = bool(needed_libs) or dt_flags_1 is not None or include_empty_dynamic
    phnum = 1  # PT_LOAD
    if interp is not None:
        phnum += 1
    if has_dynamic:
        phnum += 1

    phoff = ehdr_size
    payload_offset = phoff + phnum * phent_size

    interp_bytes = b""
    interp_off = 0
    if interp is not None:
        interp_bytes = interp.encode("utf-8") + b"\x00"
        interp_off = payload_offset
        payload_offset += len(interp_bytes)

    strtab_bytes = b""
    strtab_off = 0
    needed_offsets: list[int] = []
    if needed_libs:
        strtab_buf = bytearray(b"\x00")
        for lib in needed_libs:
            needed_offsets.append(len(strtab_buf))
            strtab_buf.extend(lib.encode("utf-8") + b"\x00")
        strtab_bytes = bytes(strtab_buf)
        strtab_off = payload_offset
        payload_offset += len(strtab_bytes)

    dyn_bytes = b""
    dyn_off = 0
    if has_dynamic:
        entry_fmt = f"{endian}iI" if is_32 else f"{endian}qQ"
        entries: list[tuple[int, int]] = []
        for off in needed_offsets:
            entries.append((static_pie_bench.DT_NEEDED, off))
        if strtab_bytes:
            entries.append((static_pie_bench.DT_STRTAB, strtab_off))
            entries.append((static_pie_bench.DT_STRSZ, len(strtab_bytes)))
        if dt_flags_1 is not None:
            entries.append((static_pie_bench.DT_FLAGS_1, dt_flags_1))
        entries.append((static_pie_bench.DT_NULL, 0))
        dyn_bytes = b"".join(struct.pack(entry_fmt, tag, val) for tag, val in entries)
        dyn_off = payload_offset
        payload_offset += len(dyn_bytes)

    total_filesz = payload_offset + trailing_pad

    def pack_phdr(
        p_type: int,
        p_offset: int,
        p_vaddr: int,
        p_filesz: int,
        p_memsz: int,
        p_flags: int = 5,
        p_align: int = 0x1000,
    ) -> bytes:
        if is_32:
            return struct.pack(
                f"{endian}IIIIIIII",
                p_type,
                p_offset,
                p_vaddr,
                p_vaddr,
                p_filesz,
                p_memsz,
                p_flags,
                p_align,
            )
        return struct.pack(
            f"{endian}IIQQQQQQ",
            p_type,
            p_flags,
            p_offset,
            p_vaddr,
            p_vaddr,
            p_filesz,
            p_memsz,
            p_align,
        )

    phdrs = [
        pack_phdr(
            static_pie_bench.PT_LOAD,
            0,
            0,
            total_filesz,
            max(total_filesz, load_memsz),
            p_flags=5,
            p_align=0x1000,
        )
    ]
    if interp is not None:
        phdrs.append(
            pack_phdr(
                static_pie_bench.PT_INTERP,
                interp_off,
                interp_off,
                len(interp_bytes),
                len(interp_bytes),
                p_flags=4,
                p_align=1,
            )
        )
    if has_dynamic:
        phdrs.append(
            pack_phdr(
                static_pie_bench.PT_DYNAMIC,
                dyn_off,
                dyn_off,
                len(dyn_bytes),
                len(dyn_bytes),
                p_flags=6,
                p_align=8,
            )
        )

    if is_32:
        ehdr_body = struct.pack(
            f"{endian}HHIIIIIHHHHHH",
            e_type,
            e_machine,
            1,
            0,
            phoff,
            0,
            0,
            ehdr_size,
            phent_size,
            phnum,
            0,
            0,
            0,
        )
    else:
        ehdr_body = struct.pack(
            f"{endian}HHIQQQIHHHHHH",
            e_type,
            e_machine,
            1,
            0,
            phoff,
            0,
            0,
            ehdr_size,
            phent_size,
            phnum,
            0,
            0,
            0,
        )

    return ident + ehdr_body + b"".join(phdrs) + interp_bytes + strtab_bytes + dyn_bytes + b"\x00" * trailing_pad


def _load_workflow_yaml(path: pathlib.Path) -> dict:
    script = (
        "require 'yaml'; require 'json'; "
        "data = YAML.safe_load(File.read(ARGV[0]), aliases: true); "
        "puts JSON.generate(data)"
    )
    result = subprocess.run(
        ["ruby", "-ryaml", "-e", script, str(path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode == 0:
        return json.loads(result.stdout)
    import yaml  # type: ignore

    return yaml.safe_load(path.read_text(encoding="utf-8"))


class ElfParsingAndVerificationTests(unittest.TestCase):
    def test_static_pie_elf64_le_passes_static_pie_verification(self) -> None:
        raw = _build_synthetic_elf(
            e_type=static_pie_bench.ET_DYN,
            interp=None,
            dt_flags_1=static_pie_bench.DF_1_PIE,
        )
        info = static_pie_bench.parse_elf_bytes(raw)
        self.assertEqual(info["elf_class"], 64)
        self.assertEqual(info["endianness"], "little")
        self.assertEqual(info["e_type_name"], "ET_DYN")
        self.assertEqual(info["e_machine_name"], "x86_64")
        self.assertFalse(info["has_pt_interp"])
        self.assertIsNone(info["interpreter"])
        self.assertTrue(info["has_df_1_pie"])
        self.assertEqual(info["dt_needed_count"], 0)
        self.assertEqual(info["detected_mode"], "static-pie")

        ok = static_pie_bench.verify_linking_mode(info, "static-pie")
        self.assertTrue(ok["ok"])
        self.assertEqual(ok["errors"], [])

        bad = static_pie_bench.verify_linking_mode(info, "dynamic")
        self.assertFalse(bad["ok"])
        self.assertIn("PT_INTERP", bad["errors"][0])

    def test_dynamic_pie_elf64_extracts_interp_and_dt_needed(self) -> None:
        interp = "/lib64/ld-linux-x86-64.so.2"
        raw = _build_synthetic_elf(
            e_type=static_pie_bench.ET_DYN,
            interp=interp,
            needed_libs=("libc.so.6", "libgcc_s.so.1"),
            dt_flags_1=static_pie_bench.DF_1_PIE,
        )
        info = static_pie_bench.parse_elf_bytes(raw)
        self.assertTrue(info["has_pt_interp"])
        self.assertEqual(info["interpreter"], interp)
        self.assertEqual(info["needed_libs"], ["libc.so.6", "libgcc_s.so.1"])
        self.assertEqual(info["dt_needed_count"], 2)
        self.assertEqual(info["detected_mode"], "dynamic-pie")

        self.assertTrue(static_pie_bench.verify_linking_mode(info, "dynamic")["ok"])
        self.assertTrue(static_pie_bench.verify_linking_mode(info, "dynamic-pie")["ok"])
        self.assertFalse(static_pie_bench.verify_linking_mode(info, "dynamic-exec")["ok"])
        fail_sp = static_pie_bench.verify_linking_mode(info, "static-pie")
        self.assertFalse(fail_sp["ok"])
        self.assertEqual(len(fail_sp["errors"]), 2)  # PT_INTERP and DT_NEEDED

    def test_static_et_exec_fails_static_pie_and_passes_static(self) -> None:
        raw = _build_synthetic_elf(e_type=static_pie_bench.ET_EXEC, interp=None)
        info = static_pie_bench.parse_elf_bytes(raw)
        self.assertEqual(info["detected_mode"], "static")
        self.assertTrue(static_pie_bench.verify_linking_mode(info, "static")["ok"])
        sp = static_pie_bench.verify_linking_mode(info, "static-pie")
        self.assertFalse(sp["ok"])
        self.assertIn("ET_DYN", sp["errors"][0])

    def test_dynamic_et_exec_classification(self) -> None:
        raw = _build_synthetic_elf(
            e_type=static_pie_bench.ET_EXEC,
            interp="/lib64/ld-linux-x86-64.so.2",
        )
        info = static_pie_bench.parse_elf_bytes(raw)
        self.assertEqual(info["detected_mode"], "dynamic-exec")
        self.assertTrue(static_pie_bench.verify_linking_mode(info, "dynamic")["ok"])
        self.assertTrue(static_pie_bench.verify_linking_mode(info, "dynamic-exec")["ok"])
        self.assertFalse(static_pie_bench.verify_linking_mode(info, "dynamic-pie")["ok"])

    def test_static_pie_with_dt_needed_rejected(self) -> None:
        raw = _build_synthetic_elf(
            e_type=static_pie_bench.ET_DYN,
            interp=None,
            needed_libs=("libc.so.6",),
        )
        info = static_pie_bench.parse_elf_bytes(raw)
        res = static_pie_bench.verify_linking_mode(info, "static-pie")
        self.assertFalse(res["ok"])
        self.assertIn("DT_NEEDED", res["errors"][0])

    def test_static_pie_without_df_1_pie_emits_warning_only(self) -> None:
        raw = _build_synthetic_elf(
            e_type=static_pie_bench.ET_DYN,
            interp=None,
            dt_flags_1=0,
        )
        info = static_pie_bench.parse_elf_bytes(raw)
        res = static_pie_bench.verify_linking_mode(info, "static-pie")
        self.assertTrue(res["ok"])
        self.assertTrue(any("DF_1_PIE" in w for w in res["warnings"]))

    def test_elf32_le_and_elf64_be_supported(self) -> None:
        raw32 = _build_synthetic_elf(
            elf_class=static_pie_bench.ELFCLASS32,
            endian="<",
            e_type=static_pie_bench.ET_DYN,
            e_machine=3,
            interp="/lib/ld-linux.so.2",
            needed_libs=("libc.so.6",),
        )
        info32 = static_pie_bench.parse_elf_bytes(raw32)
        self.assertEqual(info32["elf_class"], 32)
        self.assertEqual(info32["e_machine_name"], "i386")
        self.assertEqual(info32["interpreter"], "/lib/ld-linux.so.2")
        self.assertEqual(info32["needed_libs"], ["libc.so.6"])

        raw64_be = _build_synthetic_elf(
            elf_class=static_pie_bench.ELFCLASS64,
            endian=">",
            e_type=static_pie_bench.ET_DYN,
            e_machine=183,
            interp=None,
        )
        info64_be = static_pie_bench.parse_elf_bytes(raw64_be)
        self.assertEqual(info64_be["endianness"], "big")
        self.assertEqual(info64_be["e_machine_name"], "aarch64")
        self.assertEqual(info64_be["detected_mode"], "static-pie")

    def test_invalid_and_truncated_elf_inputs_raise(self) -> None:
        with self.assertRaises(static_pie_bench.ElfParseError):
            static_pie_bench.parse_elf_bytes(b"short")
        with self.assertRaises(static_pie_bench.ElfParseError):
            static_pie_bench.parse_elf_bytes(b"not-an-elf-file-at-all!!")
        with self.assertRaises(static_pie_bench.ElfParseError):
            static_pie_bench.parse_elf_bytes(static_pie_bench.ELF_MAGIC + bytes([9, 1]) + b"\x00" * 60)
        valid = _build_synthetic_elf(interp="/lib64/ld-linux-x86-64.so.2")
        with self.assertRaises(static_pie_bench.ElfParseError):
            static_pie_bench.parse_elf_bytes(valid[:40])

    def test_verify_rejects_unknown_expected_mode(self) -> None:
        info = static_pie_bench.parse_elf_bytes(_build_synthetic_elf())
        with self.assertRaises(ValueError):
            static_pie_bench.verify_linking_mode(info, "bogus")

    def test_parse_real_system_elf_if_available(self) -> None:
        candidate = pathlib.Path("/bin/sh")
        if candidate.is_file():
            with candidate.open("rb") as f:
                if f.read(4) == static_pie_bench.ELF_MAGIC:
                    info = static_pie_bench.parse_elf_file(candidate)
                    self.assertIn(info["elf_class"], (32, 64))
                    self.assertGreater(info["file_size_bytes"], 0)


class SizeAndMetricsTests(unittest.TestCase):
    def test_parse_size_a_text(self) -> None:
        sample = """\
target/execute-static-pie  :
section              size        addr
.text             6100000        4096
.rodata           1300000     6104096
.data               50000     7404096
.bss                16000     7454096
Total             7466000
"""
        parsed = static_pie_bench.parse_size_a_text(sample)
        self.assertEqual(parsed["text_bytes"], 6100000)
        self.assertEqual(parsed["rodata_bytes"], 1300000)
        self.assertEqual(parsed["data_bytes"], 50000)
        self.assertEqual(parsed["bss_bytes"], 16000)
        self.assertEqual(parsed["total_bytes"], 7466000)

        no_total = ".text 100 0x0\n.data 20 0x100\n"
        self.assertEqual(static_pie_bench.parse_size_a_text(no_total)["total_bytes"], 120)

    def test_interleaved_benchmark_alternates_order_and_skips_warmup(self) -> None:
        seen_order: list[str] = []
        values = {
            "dyn": [10.0, 10.2, 9.8, 10.0],
            "sp": [9.0, 9.1, 8.9, 9.0],
        }
        rss_vals = {"dyn": [4000.0, 4050.0, 4020.0, 4010.0], "sp": [3200.0, 3210.0, 3190.0, 3200.0]}
        counts = {"dyn": 0, "sp": 0}

        def fake_runner(cmd):
            label = "dyn" if cmd[0].endswith("dyn") else "sp"
            seen_order.append(label)
            idx = counts[label]
            counts[label] += 1
            return values[label][idx], rss_vals[label][idx], 0, ""

        out = static_pie_bench.run_interleaved_benchmark(
            {"dyn": "/tmp/dyn", "sp": "/tmp/sp"},
            ["--version"],
            runs=3,
            warmup=1,
            runner=fake_runner,
        )
        # Warmup round 0: dyn, sp; measured rounds 0,1,2: dyn,sp | sp,dyn | dyn,sp
        self.assertEqual(seen_order, ["dyn", "sp", "dyn", "sp", "sp", "dyn", "dyn", "sp"])
        self.assertEqual(out["dyn"]["runs"], 3)
        self.assertEqual(out["sp"]["runs"], 3)
        # Warmup values (index 0: 10.0 / 9.0) excluded -> remaining samples are indices 1,2,3
        self.assertEqual(out["dyn"]["samples_ms"], [10.2, 9.8, 10.0])
        self.assertEqual(out["sp"]["samples_ms"], [9.1, 8.9, 9.0])
        self.assertAlmostEqual(out["dyn"]["median_ms"], 10.0)
        self.assertAlmostEqual(out["sp"]["median_ms"], 9.0)
        self.assertAlmostEqual(out["dyn"]["rss_kb_median"], 4020.0)
        self.assertAlmostEqual(out["sp"]["rss_kb_median"], 3200.0)

    def test_interleaved_benchmark_raises_on_nonzero_exit(self) -> None:
        def failing_runner(_cmd):
            return 1.0, None, 2, "boom"

        with self.assertRaisesRegex(RuntimeError, "boom"):
            static_pie_bench.run_interleaved_benchmark(
                {"dyn": "/tmp/dyn", "sp": "/tmp/sp"},
                ["--version"],
                runs=1,
                warmup=0,
                runner=failing_runner,
            )

    def test_compare_metrics_and_evaluate_gates(self) -> None:
        base = static_pie_bench.summarize_samples([10.0, 10.0, 10.0], [5000.0, 5000.0, 5000.0])
        cand = static_pie_bench.summarize_samples([9.0, 9.0, 9.0], [4500.0, 4500.0, 4500.0])
        comp = static_pie_bench.compare_metrics(
            base,
            cand,
            baseline_size_bytes=1_000_000,
            candidate_size_bytes=1_050_000,
        )
        self.assertAlmostEqual(comp["wall_delta_ms"], -1.0)
        self.assertAlmostEqual(comp["wall_delta_pct"], -10.0)
        self.assertAlmostEqual(comp["speedup_pct"], 10.0)
        self.assertAlmostEqual(comp["paired_delta_pct_median"], -10.0)
        self.assertAlmostEqual(comp["rss_delta_kb"], -500.0)
        self.assertAlmostEqual(comp["rss_delta_pct"], -10.0)
        self.assertEqual(comp["size_delta_bytes"], 50_000)
        self.assertAlmostEqual(comp["size_delta_pct"], 5.0)

        elf_ok = {"dynamic": {"ok": True}, "static-pie": {"ok": True}}
        # Informational when no perf thresholds given.
        info_gate = static_pie_bench.evaluate_gates(elf_ok, {"version": comp})
        self.assertTrue(info_gate["passed"])
        self.assertEqual(info_gate["decision"], "informational")

        # Adopt on exact boundaries.
        adopt_gate = static_pie_bench.evaluate_gates(
            elf_ok,
            {"version": comp},
            baseline_size_bytes=1_000_000,
            candidate_size_bytes=1_050_000,
            min_speedup_pct=10.0,
            max_size_growth_pct=5.0,
            max_rss_growth_pct=-10.0,
        )
        self.assertTrue(adopt_gate["passed"])
        self.assertEqual(adopt_gate["decision"], "adopt")

        # Reject when any threshold fails.
        reject_gate = static_pie_bench.evaluate_gates(
            elf_ok,
            {"version": comp},
            baseline_size_bytes=1_000_000,
            candidate_size_bytes=1_200_000,
            min_speedup_pct=15.0,
            max_wall_regression_pct=-12.0,
            max_rss_growth_pct=-20.0,
            max_size_growth_pct=10.0,
        )
        self.assertFalse(reject_gate["passed"])
        self.assertEqual(reject_gate["decision"], "reject")
        self.assertEqual(
            set(reject_gate["failed_checks"]),
            {
                "size_growth",
                "min_speedup:version",
                "max_wall_regression:version",
                "max_rss_growth:version",
            },
        )

        # ELF failure takes precedence.
        elf_bad = {
            "dynamic": {"ok": True},
            "static-pie": {"ok": False, "errors": ["found PT_INTERP"]},
        }
        bad_gate = static_pie_bench.evaluate_gates(elf_bad, {"version": comp})
        self.assertFalse(bad_gate["passed"])
        self.assertEqual(bad_gate["decision"], "verification-failed")
        self.assertIn("elf_verification", bad_gate["failed_checks"])

    def test_parse_workload_spec(self) -> None:
        wl = static_pie_bench.parse_workload_spec("help=--help --short")
        self.assertEqual(wl.name, "help")
        self.assertEqual(wl.args, ("--help", "--short"))
        with self.assertRaises(ValueError):
            static_pie_bench.parse_workload_spec("missing-equals")
        with self.assertRaises(ValueError):
            static_pie_bench.parse_workload_spec("=args")
        with self.assertRaises(ValueError):
            static_pie_bench.parse_workload_spec("empty=   ")


class CliAndReportTests(unittest.TestCase):
    def test_dry_run_emits_plan_json_and_markdown_without_executing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            json_out = root / "dry.json"
            md_out = root / "dry.md"

            def exploding_runner(_cmd):
                raise AssertionError("dry-run must not execute binaries")

            with contextlib.redirect_stdout(io.StringIO()):
                rc = static_pie_bench.main(
                    [
                        "--dynamic",
                        str(root / "missing-dyn"),
                        "--static-pie",
                        str(root / "missing-sp"),
                        "--manifest-dir",
                        str(root / "manifests"),
                        "--runs",
                        "5",
                        "--warmup",
                        "1",
                        "--dry-run",
                        "--json-out",
                        str(json_out),
                        "--markdown-out",
                        str(md_out),
                    ],
                    runner=exploding_runner,
                )
            self.assertEqual(rc, 0)
            payload = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(payload["schema_version"], 1)
            self.assertEqual(payload["status"], "dry-run")
            self.assertEqual(payload["decision"], "dry-run")
            self.assertEqual(payload["config"], {"runs": 5, "warmup": 1})
            self.assertTrue(payload["plan"]["steps"])
            md = md_out.read_text(encoding="utf-8")
            self.assertIn("### Dry-Run Plan", md)
            self.assertIn("`dry-run`", md)

    def test_elf_only_check_passes_and_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            dyn = root / "execute-dynamic"
            sp_ok = root / "execute-static-pie"
            sp_bad = root / "execute-bad"
            dyn.write_bytes(
                _build_synthetic_elf(
                    e_type=static_pie_bench.ET_DYN,
                    interp="/lib64/ld-linux-x86-64.so.2",
                    needed_libs=("libc.so.6",),
                )
            )
            sp_ok.write_bytes(
                _build_synthetic_elf(
                    e_type=static_pie_bench.ET_DYN,
                    interp=None,
                    dt_flags_1=static_pie_bench.DF_1_PIE,
                )
            )
            sp_bad.write_bytes(
                _build_synthetic_elf(
                    e_type=static_pie_bench.ET_DYN,
                    interp="/lib64/ld-linux-x86-64.so.2",
                )
            )

            json_ok = root / "ok.json"
            with contextlib.redirect_stdout(io.StringIO()):
                rc_ok = static_pie_bench.main(
                    [
                        "--dynamic",
                        str(dyn),
                        "--static-pie",
                        str(sp_ok),
                        "--elf-only",
                        "--check",
                        "--json-out",
                        str(json_ok),
                    ]
                )
            self.assertEqual(rc_ok, 0)
            self.assertTrue(json.loads(json_ok.read_text())["gates"]["elf_ok"])

            json_bad = root / "bad.json"
            with contextlib.redirect_stdout(io.StringIO()):
                rc_bad = static_pie_bench.main(
                    [
                        "--dynamic",
                        str(dyn),
                        "--static-pie",
                        str(sp_bad),
                        "--elf-only",
                        "--check",
                        "--json-out",
                        str(json_bad),
                    ]
                )
            self.assertEqual(rc_bad, 1)
            bad_data = json.loads(json_bad.read_text())
            self.assertEqual(bad_data["status"], "failed")
            self.assertEqual(bad_data["decision"], "verification-failed")

    def test_full_cli_benchmark_with_musl_and_thresholds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            dyn = root / "execute-dynamic"
            sp = root / "execute-static-pie"
            musl = root / "execute-musl"
            manifests = root / "manifests"
            manifests.mkdir()

            dyn.write_bytes(
                _build_synthetic_elf(
                    e_type=static_pie_bench.ET_DYN,
                    interp="/lib64/ld-linux-x86-64.so.2",
                    needed_libs=("libc.so.6",),
                    trailing_pad=100,
                )
            )
            sp.write_bytes(
                _build_synthetic_elf(
                    e_type=static_pie_bench.ET_DYN,
                    interp=None,
                    dt_flags_1=static_pie_bench.DF_1_PIE,
                    trailing_pad=110,
                )
            )
            musl.write_bytes(
                _build_synthetic_elf(
                    e_type=static_pie_bench.ET_EXEC,
                    interp=None,
                    trailing_pad=90,
                )
            )
            for p in (dyn, sp, musl):
                p.chmod(p.stat().st_mode | stat.S_IXUSR)

            def fake_runner(cmd):
                exe = cmd[0]
                if exe.endswith("execute-dynamic"):
                    return 12.0, 4200.0, 0, ""
                if exe.endswith("execute-static-pie"):
                    return 10.0, 3900.0, 0, ""
                return 8.0, 2600.0, 0, ""

            json_out = root / "report.json"
            md_out = root / "report.md"
            stdout_buf = io.StringIO()
            with contextlib.redirect_stdout(stdout_buf):
                rc = static_pie_bench.main(
                    [
                        "--dynamic",
                        str(dyn),
                        "--static-pie",
                        str(sp),
                        "--musl",
                        str(musl),
                        "--manifest-dir",
                        str(manifests),
                        "--runs",
                        "3",
                        "--warmup",
                        "1",
                        "--min-speedup-pct",
                        "10.0",
                        "--max-rss-growth-pct",
                        "0.0",
                        "--check",
                        "--json-out",
                        str(json_out),
                        "--summary-out",
                        str(md_out),
                        "--format",
                        "json",
                    ],
                    runner=fake_runner,
                )
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(stdout_buf.getvalue())["decision"], "adopt")
            report = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(report["status"], "ok")
            self.assertEqual(report["decision"], "adopt")
            self.assertIn("musl", report["elf_verification"])
            self.assertIn("version", report["comparisons"])
            self.assertIn("startup", report["comparisons"])
            self.assertIn("musl", report["workloads"]["version"]["results"])
            md = md_out.read_text(encoding="utf-8")
            self.assertIn("### ELF Verification", md)
            self.assertIn("### Binary Size & Sections", md)
            self.assertIn("### Cold-Start Timing & RSS", md)
            self.assertIn("### Gate Checks", md)

            # Tight speedup requirement triggers exit 1 under --check.
            with contextlib.redirect_stdout(io.StringIO()):
                rc_fail = static_pie_bench.main(
                    [
                        "--dynamic",
                        str(dyn),
                        "--static-pie",
                        str(sp),
                        "--runs",
                        "2",
                        "--warmup",
                        "0",
                        "--min-speedup-pct",
                        "50.0",
                        "--check",
                    ],
                    runner=fake_runner,
                )
            self.assertEqual(rc_fail, 1)

    def test_missing_binaries_and_allow_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            with contextlib.redirect_stdout(io.StringIO()):
                rc_fail = static_pie_bench.main(
                    ["--dynamic", str(root / "no-dyn"), "--static-pie", str(root / "no-sp")]
                )
            self.assertEqual(rc_fail, 1)

            skip_json = root / "skip.json"
            with contextlib.redirect_stdout(io.StringIO()):
                rc_skip = static_pie_bench.main(
                    [
                        "--dynamic",
                        str(root / "no-dyn"),
                        "--static-pie",
                        str(root / "no-sp"),
                        "--allow-missing-binaries",
                        "--json-out",
                        str(skip_json),
                    ]
                )
            self.assertEqual(rc_skip, 0)
            self.assertEqual(json.loads(skip_json.read_text())["status"], "skipped")

    def test_subprocess_cli_invalid_runs_returns_2(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(TOOL_PATH), "--runs", "0"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 2)


class WorkflowValidationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflow = _load_workflow_yaml(WORKFLOW_PATH)

    def test_workflow_preserves_existing_jobs_and_adds_static_pie_cold_start(self) -> None:
        self.assertEqual(self.workflow.get("permissions"), {"contents": "read"})
        jobs = self.workflow.get("jobs", {})
        for expected in (
            "static-pie",
            "cpu-tiers",
            "pgo",
            "bolt",
            "cpu-variants",
            "static-pie-cold-start",
        ):
            self.assertIn(expected, jobs)

        self.assertIs(jobs["bolt"].get("continue-on-error"), True)
        self.assertIs(jobs["cpu-variants"].get("continue-on-error"), True)
        self.assertIs(jobs["static-pie-cold-start"].get("continue-on-error"), True)

        sp_steps = jobs["static-pie-cold-start"]["steps"]
        runs = "\n".join(step.get("run", "") for step in sp_steps)
        self.assertIn("tools/static_pie_bench.py", runs)
        self.assertIn("target-feature=+crt-static", runs)
        self.assertIn("relocation-model=pie", runs)
        self.assertIn("--check", runs)
        self.assertIn("--json-out", runs)
        self.assertIn("GITHUB_STEP_SUMMARY", runs)

        upload_steps = [
            step for step in sp_steps if str(step.get("uses", "")).startswith("actions/upload-artifact@")
        ]
        self.assertEqual(len(upload_steps), 1)
        self.assertEqual(upload_steps[0].get("if"), "always()")

    def test_all_uses_steps_pinned_to_known_40_char_shas(self) -> None:
        checked = 0
        for job_name, job in self.workflow["jobs"].items():
            for idx, step in enumerate(job.get("steps", [])):
                uses = step.get("uses")
                if uses is None:
                    continue
                checked += 1
                with self.subTest(job=job_name, step_index=idx, uses=uses):
                    self.assertRegex(uses, PINNED_ACTION_RE)
                    action, sha = uses.split("@", 1)
                    if action in EXPECTED_ACTION_SHAS:
                        self.assertEqual(sha, EXPECTED_ACTION_SHAS[action])
        self.assertGreaterEqual(checked, 20)


if __name__ == "__main__":
    unittest.main()
