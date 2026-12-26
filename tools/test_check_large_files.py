"""Tests for tools/check_large_files.py. Run with: python3 -m unittest -v tools/test_check_large_files.py"""

from __future__ import annotations

import contextlib
import io
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_large_files as gate  # noqa: E402

REPO = Path(__file__).resolve().parent.parent


class CheckLargeFilesTestBase(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def write(self, rel: str, data: bytes) -> str:
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return rel

    def init_git_and_track(self, *rels: str) -> None:
        subprocess.run(["git", "-C", str(self.root), "init", "-q"], check=True)
        if rels:
            subprocess.run(["git", "-C", str(self.root), "add", "--", *rels], check=True)

    def run_main(self, *args: str) -> tuple[int, str, str]:
        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = gate.main(["--root", str(self.root), *args])
        return code, out.getvalue(), err.getvalue()

    def run_check(self, *paths: str) -> tuple[int, str]:
        code, out, _ = self.run_main(*paths)
        return code, out


@unittest.skipUnless(shutil.which("git"), "git is required for baseline tests")
class BaselineRatchetTests(CheckLargeFilesTestBase):
    def test_write_baseline_and_pass_on_unchanged_tree(self):
        b1 = self.write("benchmarks/run-20261016/sample.bin", b"\x7fELF" + b"\x00" * 100)
        b2 = self.write("bin/execute", b"\xcf\xfa\xed\xfe" + b"\x00" * 50)
        t1 = self.write("src/lib.rs", b"pub fn ok() {}\n")
        self.init_git_and_track(b1, b2, t1)

        baseline = self.root / "tools/large_files_baseline.json"
        code, out, err = self.run_main("--baseline", str(baseline), "--write-baseline")
        self.assertEqual(code, 0, err)
        self.assertTrue(baseline.is_file())
        self.assertIn("wrote baseline", out)

        data = json.loads(baseline.read_text(encoding="utf-8"))
        self.assertEqual(data["schema_version"], gate.SCHEMA_VERSION)
        self.assertEqual(data["max_bytes"], gate.MAX_BYTES)
        self.assertEqual(data["total_files"], 2)
        self.assertEqual(data["total_bytes"], 104 + 54)
        self.assertEqual(
            [e["path"] for e in data["entries"]],
            ["benchmarks/run-20261016/sample.bin", "bin/execute"],
        )

        code, out, err = self.run_main("--baseline", str(baseline))
        self.assertEqual(code, 0, out + err)
        self.assertIn("baseline satisfied", out)
        self.assertIn("2 legacy file(s)", out)
        self.assertIn("158 bytes", out)

    def test_baseline_refuses_new_binary_archive_and_large_file(self):
        legacy = self.write("benchmarks/run-20261016/old.xz", b"\xfd7zXZ\x00" + b"\x00" * 32)
        self.init_git_and_track(legacy)
        baseline = self.root / "baseline.json"
        self.assertEqual(self.run_main("--baseline", str(baseline), "--write-baseline")[0], 0)

        new_elf = self.write("tools/new-elf", b"\x7fELF" + b"\x00" * 16)
        new_zip = self.write("evidence/new.zip", b"PK\x03\x04" + b"\x00" * 16)
        new_big = self.write("data/new.json", b"{" + b" " * gate.MAX_BYTES + b"}")
        subprocess.run(
            ["git", "-C", str(self.root), "add", "--", new_elf, new_zip, new_big], check=True
        )

        code, out, _ = self.run_main("--baseline", str(baseline))
        self.assertEqual(code, 1)
        self.assertIn("NEW: data/new.json", out)
        self.assertIn("NEW: evidence/new.zip", out)
        self.assertIn("NEW: tools/new-elf", out)
        self.assertIn("3 new", out)

    def test_baseline_refuses_grown_legacy_file(self):
        legacy = self.write("benchmarks/run-20261016/old.bin", b"\x7fELF" + b"\x00" * 100)
        self.init_git_and_track(legacy)
        baseline = self.root / "baseline.json"
        self.assertEqual(self.run_main("--baseline", str(baseline), "--write-baseline")[0], 0)

        self.write(legacy, b"\x7fELF" + b"\x00" * 200)
        code, out, _ = self.run_main("--baseline", str(baseline))
        self.assertEqual(code, 1)
        self.assertIn("GROWN: benchmarks/run-20261016/old.bin", out)
        self.assertIn("+100 bytes", out)
        self.assertIn("1 grown", out)

    def test_baseline_fails_when_entry_disappears_or_cleans_up_to_ratchet_down(self):
        legacy_a = self.write("benchmarks/run-20261016/a.bin", b"\x7fELF" + b"\x00" * 40)
        legacy_b = self.write("work/patch.xz", b"\xfd7zXZ\x00" + b"\x00" * 20)
        self.init_git_and_track(legacy_a, legacy_b)
        baseline = self.root / "baseline.json"
        self.assertEqual(self.run_main("--baseline", str(baseline), "--write-baseline")[0], 0)

        (self.root / legacy_a).unlink()
        self.write(legacy_b, b"tiny summary text\n")

        code, out, _ = self.run_main("--baseline", str(baseline))
        self.assertEqual(code, 1)
        self.assertIn("RESOLVED: benchmarks/run-20261016/a.bin", out)
        self.assertIn("RESOLVED: work/patch.xz", out)
        self.assertIn("--write-baseline", out)
        self.assertIn("2 resolved", out)

        # Updating the baseline ratchets down to zero and passes cleanly.
        self.assertEqual(self.run_main("--baseline", str(baseline), "--write-baseline")[0], 0)
        code, out, _ = self.run_main("--baseline", str(baseline))
        self.assertEqual(code, 0)
        self.assertIn("0 legacy file(s)", out)

    def test_scoped_paths_with_baseline(self):
        legacy = self.write("benchmarks/run-20261016/old.bin", b"\x7fELF" + b"\x00" * 40)
        self.init_git_and_track(legacy)
        baseline = self.root / "baseline.json"
        self.assertEqual(self.run_main("--baseline", str(baseline), "--write-baseline")[0], 0)

        clean = self.write("src/new.rs", b"fn ok() {}\n")
        code, out, _ = self.run_main("--baseline", str(baseline), clean)
        self.assertEqual(code, 0, out)

        bad = self.write("src/bad.exe", b"MZ" + b"\x00" * 40)
        code, out, _ = self.run_main("--baseline", str(baseline), bad)
        self.assertEqual(code, 1)
        self.assertIn("NEW: src/bad.exe", out)

        # Scoped check on a now-deleted baseline entry still reports RESOLVED.
        (self.root / legacy).unlink()
        code, out, _ = self.run_main("--baseline", str(baseline), legacy)
        self.assertEqual(code, 1)
        self.assertIn("RESOLVED: benchmarks/run-20261016/old.bin", out)

    def test_strict_ignores_baseline(self):
        legacy = self.write("benchmarks/run-20261016/old.bin", b"\x7fELF" + b"\x00" * 40)
        self.init_git_and_track(legacy)
        baseline = self.root / "baseline.json"
        self.assertEqual(self.run_main("--baseline", str(baseline), "--write-baseline")[0], 0)

        code, out, _ = self.run_main("--baseline", str(baseline), "--strict")
        self.assertEqual(code, 1)
        self.assertIn("benchmarks/run-20261016/old.bin", out)
        self.assertIn("1 file(s) flagged", out)

        (self.root / legacy).unlink()
        code, out, _ = self.run_main("--strict")
        self.assertEqual(code, 0)
        self.assertIn("none flagged", out)

    def test_report_migration_output(self):
        f1 = self.write(
            "benchmarks/graph-proof-20261016/run.zip",
            b"PK\x03\x04" + b"\x00" * (gate.MAX_BYTES + 10),
        )
        f2 = self.write("benchmarks/misc/sample.tar.gz", b"\x1f\x8b" + b"\x00" * 100)
        f3 = self.write("bin/execute", b"\xcf\xfa\xed\xfe" + b"\x00" * 200)
        f4 = self.write("work/runner/patch.xz", b"\xfd7zXZ\x00" + b"\x00" * 50)
        self.init_git_and_track(f1, f2, f3, f4)

        code, out, err = self.run_main("--report-migration")
        self.assertEqual(code, 0, err)
        self.assertIn("Tracked bloat migration plan: 4 file(s)", out)
        self.assertIn("By category:", out)
        self.assertIn("archive:", out)
        self.assertIn("executable:", out)
        self.assertIn("evidence-20261016:", out)
        self.assertIn("evidence-benchmarks:", out)
        self.assertIn("release-history:", out)
        self.assertIn("work-patch-preimages:", out)
        self.assertIn("Largest files:", out)
        self.assertIn("benchmarks/graph-proof-20261016/run.zip", out)
        self.assertIn("Recommended externalization steps:", out)

    def test_report_migration_when_clean(self):
        t1 = self.write("src/lib.rs", b"fn ok() {}\n")
        self.init_git_and_track(t1)
        code, out, _ = self.run_main("--report-migration")
        self.assertEqual(code, 0)
        self.assertIn("0 file(s)", out)
        self.assertIn("satisfies strict policy", out)

    def test_invalid_cli_combinations_and_bad_baseline(self):
        t1 = self.write("src/lib.rs", b"fn ok() {}\n")
        self.init_git_and_track(t1)

        self.assertEqual(self.run_main("--write-baseline", t1)[0], 2)
        self.assertEqual(self.run_main("--write-baseline", "--strict")[0], 2)
        self.assertEqual(self.run_main("--baseline", str(self.root / "missing.json"))[0], 2)

        bad_json = self.root / "bad.json"
        bad_json.write_text('{"entries": "not-a-list"}\n', encoding="utf-8")
        self.assertEqual(self.run_main("--baseline", str(bad_json))[0], 2)


class SizeAndMagicTests(CheckLargeFilesTestBase):
    def test_two_megabyte_binary_under_benchmarks_fails(self):
        rel = self.write("benchmarks/run/test-binary", b"\x00" * (2 * 1024 * 1024))
        code, out = self.run_check(rel)
        self.assertEqual(code, 1)
        self.assertIn("benchmarks/run/test-binary", out)
        self.assertIn("over the", out)

    def test_large_zip_reports_both_size_and_magic(self):
        rel = self.write("benchmarks/run/evidence.zip", b"PK\x03\x04" + b"\x00" * (gate.MAX_BYTES + 1))
        code, out = self.run_check(rel)
        self.assertEqual(code, 1)
        self.assertIn("over the", out)
        self.assertIn("zip archive content", out)

    def test_ten_kilobyte_text_file_passes(self):
        rel = self.write("src/notes.rs", b"fn main() {}\n" * 800)
        code, out = self.run_check(rel)
        self.assertEqual(code, 0, out)

    def test_exactly_the_limit_passes(self):
        rel = self.write("data/limit.txt", b"a" * gate.MAX_BYTES)
        self.assertEqual(self.run_check(rel)[0], 0)

    def test_small_elf_executable_fails(self):
        rel = self.write("tools/helper", b"\x7fELF" + b"\x00" * 100)
        code, out = self.run_check(rel)
        self.assertEqual(code, 1)
        self.assertIn("ELF executable", out)

    def test_small_macho_executables_fail(self):
        for name, magic in (
            ("macho32", b"\xfe\xed\xfa\xce"),
            ("macho64", b"\xcf\xfa\xed\xfe"),
            ("universal", b"\xca\xfe\xba\xbe"),
            ("universal64", b"\xca\xfe\xba\xbf"),
        ):
            with self.subTest(name=name):
                rel = self.write(f"bin/{name}", magic + b"\x00" * 32)
                code, out = self.run_check(rel)
                self.assertEqual(code, 1)
                self.assertIn("Mach-O", out)

    def test_small_pe_executable_fails(self):
        rel = self.write("bin/tool.exe", b"MZ" + b"\x00" * 64)
        code, out = self.run_check(rel)
        self.assertEqual(code, 1)
        self.assertIn("Windows executable", out)

    def test_small_zip_archives_fail(self):
        for name, magic in (("data.zip", b"PK\x03\x04"), ("empty.zip", b"PK\x05\x06")):
            with self.subTest(name=name):
                rel = self.write(f"evidence/{name}", magic + b"\x00" * 100)
                code, out = self.run_check(rel)
                self.assertEqual(code, 1)
                self.assertIn("zip archive", out)

    def test_gzip_archive_fails(self):
        rel = self.write("evidence/raw.tar.gz", b"\x1f\x8b" + b"\x00" * 100)
        code, out = self.run_check(rel)
        self.assertEqual(code, 1)
        self.assertIn("gzip archive", out)

    def test_xz_archive_fails(self):
        rel = self.write("work/patch.xz", b"\xfd7zXZ\x00" + b"\x00" * 100)
        code, out = self.run_check(rel)
        self.assertEqual(code, 1)
        self.assertIn("xz archive", out)

    def test_tar_magic_at_offset_257_fails(self):
        header = bytearray(512)
        header[257:262] = b"ustar"
        rel = self.write("evidence/run.tar", bytes(header))
        code, out = self.run_check(rel)
        self.assertEqual(code, 1)
        self.assertIn("tar archive", out)

    def test_allow_listed_blob_may_be_large_and_binary(self):
        rel = self.write(
            "src/bundled_manifests/bodies.bin", b"\x1f\x8b" + b"\x00" * (2 * 1024 * 1024)
        )
        self.assertEqual(self.run_check(rel)[0], 0)

    def test_allow_list_is_exact_for_other_bundled_files(self):
        rel = self.write("src/bundled_manifests/other.bin", b"\x00" * (2 * 1024 * 1024))
        self.assertEqual(self.run_check(rel)[0], 1)

    def test_missing_path_is_skipped(self):
        self.assertEqual(self.run_check("benchmarks/deleted-in-worktree.bin")[0], 0)

    def test_text_file_mentioning_elf_mid_content_passes(self):
        rel = self.write("docs/note.md", b"The header starts with \x7fELF in binaries only.\n")
        self.assertEqual(self.run_check(rel)[0], 0)


@unittest.skipUnless(shutil.which("git"), "git is required to read attributes")
class ArchiveAttributeTests(unittest.TestCase):
    def check_export_ignore(self, rel: str) -> str:
        result = subprocess.run(
            ["git", "-C", str(REPO), "check-attr", "export-ignore", "--", rel],
            capture_output=True,
            text=True,
            check=True,
        )
        return result.stdout.strip()

    def test_evidence_and_archives_are_export_ignored(self):
        for rel in (
            "benchmarks/synthetic/test-binary",
            "work/graph-transport-e2e-paired-runner/graph-collector-candidate.patch.xz",
            "bin/execute",
            "some/dir/artifact.zip",
            "some/dir/raw.tar.xz",
            "some/dir/raw.tar.gz",
            "some/dir/file.xz",
            "some/dir/file.gz",
        ):
            with self.subTest(rel=rel):
                self.assertEqual(self.check_export_ignore(rel), f"{rel}: export-ignore: set")

    def test_source_and_runtime_paths_are_not_export_ignored(self):
        for rel in ("src/lib.rs", "src/bundled_manifests/bodies.bin"):
            with self.subTest(rel=rel):
                self.assertTrue(self.check_export_ignore(rel).endswith("unspecified"), rel)


if __name__ == "__main__":
    unittest.main()
