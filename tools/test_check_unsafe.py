"""Tests for tools/check_unsafe.py. Run with: python -m unittest tools/test_check_unsafe.py"""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_unsafe as gate  # noqa: E402


class DocumentedTests(unittest.TestCase):
    def check_lines(self, snippet: list[str], unsafe_line: int) -> bool:
        return gate.documented(snippet, unsafe_line - 1)

    def test_safety_comment_inside_assert_is_accepted(self):
        lines = [
            "        assert_eq!(",
            "            // SAFETY: restoring the owner lets TempDir clean up.",
            "            unsafe { libc::chown(c_path.as_ptr(), libc::geteuid(), 0) },",
            "            0",
            "        );",
        ]
        self.assertTrue(self.check_lines(lines, 3))

    def test_safety_comment_before_or_unsafe_is_accepted(self):
        lines = [
            "            if flags == -1",
            "                // SAFETY: F_SETFD reads no memory; a failure returns -1.",
            "                || unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } == -1",
        ]
        self.assertTrue(self.check_lines(lines, 3))

    def test_safety_comment_inside_block_expression_is_accepted(self):
        lines = [
            "    let actual = {",
            "        // SAFETY: names is a writable buffer of `size` bytes.",
            "        unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), len) }",
            "    };",
        ]
        self.assertTrue(self.check_lines(lines, 3))

    def test_safety_comment_on_same_line_is_accepted(self):
        lines = [
            "    unsafe { libc::getpid() } // SAFETY: getpid cannot fail.",
        ]
        self.assertTrue(self.check_lines(lines, 1))

    def test_wrapped_multiline_safety_comment_is_accepted(self):
        lines = [
            "    let value = wrap(",
            "        // SAFETY: pointer is valid for the duration of this call",
            "        // and properly aligned for the target type.",
            "        unsafe { libc::fstat(fd, &mut stat) },",
            "    );",
        ]
        self.assertTrue(self.check_lines(lines, 4))

    def test_comment_separated_by_blank_line_is_rejected(self):
        lines = [
            "    // SAFETY: separated by a blank line.",
            "",
            "    unsafe { libc::getpid() };",
        ]
        self.assertFalse(self.check_lines(lines, 3))

    def test_comment_separated_by_code_is_rejected(self):
        lines = [
            "        // SAFETY: stale comment for the block above.",
            "        assert_eq!(",
            "            unsafe { libc::chown(c_path.as_ptr(), libc::geteuid(), 0) },",
            "            0",
            "        );",
        ]
        self.assertFalse(self.check_lines(lines, 3))

    def test_unsafe_impl_requires_safety_comment(self):
        path = gate.ROOT / "src" / "ipc" / "windows.rs"
        impls = [(line, ok) for line, kind, ok in gate.scan(path) if kind == "impl"]
        self.assertTrue(impls, "expected an unsafe impl in ipc/windows.rs")
        for _, ok in impls:
            self.assertTrue(ok)

    def test_undocumented_unsafe_impl_is_flagged_by_scan(self):
        with tempfile.TemporaryDirectory() as tmp:
            sample = Path(tmp) / "sample.rs"
            sample.write_text(
                "struct Handle(*mut u8);\n"
                "unsafe impl Send for Handle {}\n"
                "// SAFETY: immutable wrapper.\n"
                "unsafe impl Sync for Handle {}\n",
                encoding="utf-8",
            )
            self.assertEqual(gate.scan(sample), [(2, "impl", False), (4, "impl", True)])

    def test_string_literal_unsafe_is_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            sample = Path(tmp) / "sample.rs"
            sample.write_text(
                'let msg = "unsafe { not_real } and unsafe impl Send for Foo {}";\n',
                encoding="utf-8",
            )
            self.assertEqual(gate.scan(sample), [])
            self.assertEqual(gate.scan_audit(sample), [])


class AuditAndSummaryTests(unittest.TestCase):
    def test_audit_classifies_categories_and_counts_fns_blocks_impls(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            posix = base / "src" / "posix_mod.rs"
            posix.parent.mkdir(parents=True)
            posix.write_text(
                "/// # Safety\n"
                "/// Caller guarantees fd is valid.\n"
                "unsafe fn helper(fd: i32) -> i32 {\n"
                "    // SAFETY: fcntl checks fd validity.\n"
                "    unsafe { libc::fcntl(fd, libc::F_GETFD) }\n"
                "}\n"
                "#[cfg(target_os = \"macos\")]\n"
                "fn mac_only() {\n"
                "    // SAFETY: kqueue takes no pointers.\n"
                "    unsafe { libc::kqueue() };\n"
                "}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    #[test]\n"
                "    fn checks() {\n"
                "        // SAFETY: test call.\n"
                "        unsafe { libc::getpid() };\n"
                "    }\n"
                "}\n",
                encoding="utf-8",
            )
            win = base / "src" / "win_windows.rs"
            win.write_text(
                "struct Pipe(*mut u8);\n"
                "// SAFETY: kernel handle is not thread-affine.\n"
                "unsafe impl Send for Pipe {}\n"
                "fn close(h: isize) {\n"
                "    // SAFETY: caller transferred ownership.\n"
                "    unsafe { CloseHandle(h) };\n"
                "}\n",
                encoding="utf-8",
            )
            old_root = gate.ROOT
            try:
                gate.ROOT = base
                audit = gate.build_audit([posix, win])
            finally:
                gate.ROOT = old_root

            self.assertEqual(audit["totals"]["blocks"], 4)
            self.assertEqual(audit["totals"]["impls"], 1)
            self.assertEqual(audit["totals"]["fns"], 1)
            self.assertEqual(audit["totals"]["total"], 6)
            self.assertEqual(audit["totals"]["undocumented_blocks_and_impls"], 0)
            self.assertEqual(audit["totals"]["undocumented_fns"], 0)

            self.assertEqual(audit["by_category"][gate.CATEGORY_POSIX]["total"], 2)
            self.assertEqual(audit["by_category"][gate.CATEGORY_MACOS]["total"], 1)
            self.assertEqual(audit["by_category"][gate.CATEGORY_TEST]["total"], 1)
            self.assertEqual(audit["by_category"][gate.CATEGORY_WIN32]["total"], 2)

            summary = gate.format_summary(audit)
            self.assertIn("POSIX FFI", summary)
            self.assertIn("Win32 FFI", summary)
            self.assertIn("macOS FFI", summary)
            self.assertIn("test-only", summary)
            self.assertIn("5 unsafe blocks and impls, 0 without a SAFETY: comment", summary)

    def test_not_windows_cfg_is_not_classified_as_win32(self):
        with tempfile.TemporaryDirectory() as tmp:
            sample = Path(tmp) / "src" / "unix_only.rs"
            sample.parent.mkdir(parents=True)
            sample.write_text(
                "#[cfg(not(windows))]\n"
                "fn pid() {\n"
                "    // SAFETY: getpid cannot fail.\n"
                "    unsafe { libc::getpid() };\n"
                "}\n",
                encoding="utf-8",
            )
            entries = gate.scan_audit(sample, relative="src/unix_only.rs")
            self.assertEqual(len(entries), 1)
            self.assertEqual(entries[0]["category"], gate.CATEGORY_POSIX)

    def test_audit_json_and_summary_cli_modes(self):
        stdout_json = io.StringIO()
        with contextlib.redirect_stdout(stdout_json):
            rc = gate.main(["--audit-json"])
        self.assertEqual(rc, 0)
        payload = json.loads(stdout_json.getvalue())
        self.assertIn("totals", payload)
        self.assertIn("by_category", payload)
        self.assertIn("by_file", payload)
        for cat in gate.CATEGORIES:
            self.assertIn(cat, payload["by_category"])
        self.assertGreater(payload["totals"]["blocks"], 0)
        self.assertGreater(payload["totals"]["impls"], 0)
        self.assertGreater(payload["totals"]["fns"], 0)
        self.assertEqual(payload["totals"]["undocumented_blocks_and_impls"], 0)

        stdout_summary = io.StringIO()
        with contextlib.redirect_stdout(stdout_summary):
            rc_summary = gate.main(["--summary"])
        self.assertEqual(rc_summary, 0)
        text = stdout_summary.getvalue()
        self.assertIn("Unsafe inventory by category:", text)
        self.assertIn("Unsafe inventory by file:", text)
        self.assertIn("0 without a SAFETY: comment", text)


class UnsafeGateTests(unittest.TestCase):
    def test_every_unsafe_block_in_the_tree_is_documented(self):
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            rc = gate.main([])
        self.assertEqual(rc, 0)
        self.assertIn("unsafe blocks and impls, 0 without a SAFETY: comment", stdout.getvalue())


if __name__ == "__main__":
    unittest.main()
