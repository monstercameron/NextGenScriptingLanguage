"""Tests for tools/aur.py tag pinning, pkgver normalization, .SRCINFO verification,
and packaging/debian templates. Run with: python3 -m unittest -v tools/test_aur_tag.py"""

from __future__ import annotations

import hashlib
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import aur  # noqa: E402
import release  # noqa: E402

REPO = Path(__file__).resolve().parent.parent


def read_pkgbuild_value(text: str, key: str) -> str:
    for line in text.splitlines():
        if line.startswith(key + "="):
            return line[len(key) + 1 :]
    raise AssertionError("no " + key + "= line")


class CheckedInPkgbuildTests(unittest.TestCase):
    def test_checked_in_pkgbuilds_match_repository_version_and_normalized_pkgver(self):
        version = release.version(REPO)
        expected_pkgver = aur.arch_pkgver(version)
        self.assertEqual(version, "0.9.0-rc.5")
        self.assertEqual(expected_pkgver, "0.9.0rc5")
        for name in aur.PACKAGES:
            text = (REPO / "packaging/aur" / name / "PKGBUILD").read_text()
            self.assertEqual(read_pkgbuild_value(text, "_tag"), version, name)
            self.assertEqual(read_pkgbuild_value(text, "pkgver"), expected_pkgver, name)

    def test_checked_in_pkgbuilds_produce_valid_srcinfo(self):
        if shutil.which("makepkg") is None:
            self.skipTest("makepkg is not available on this host")
        version = release.version(REPO)
        expected_pkgver = aur.arch_pkgver(version)
        for name in aur.PACKAGES:
            pkgdir = REPO / "packaging/aur" / name
            srcinfo = aur.verify_pkgbuild_srcinfo(
                pkgdir, name, expected_pkgver, require_checksums=False
            )
            self.assertIn("pkgver = " + expected_pkgver, srcinfo)


class VersionNormalizationTests(unittest.TestCase):
    def test_arch_pkgver_normalizes_prereleases(self):
        cases = {
            "0.9.0": "0.9.0",
            "0.9.0-rc.5": "0.9.0rc5",
            "0.9.0-alpha.1": "0.9.0alpha1",
            "0.9.0-beta.2": "0.9.0beta2",
            "1.2.3-rc.10": "1.2.3rc10",
        }
        for raw, expected in cases.items():
            self.assertEqual(aur.arch_pkgver(raw), expected)

    def test_vercmp_sorts_prerelease_before_final_release(self):
        if shutil.which("vercmp") is None:
            self.skipTest("vercmp is not available on this host")
        result = subprocess.run(
            ["vercmp", aur.arch_pkgver("0.9.0-rc.5"), "0.9.0"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(result.stdout.strip(), "-1")


class SrcinfoVerificationTests(unittest.TestCase):
    def setUp(self):
        self.digest = hashlib.sha256(b"payload").hexdigest()
        self.valid_srcinfo = (
            "pkgbase = execute\n"
            "\tpkgver = 0.9.0rc5\n"
            "\tpkgrel = 1\n"
            "\tsource = NextGenScriptingLanguage-0.9.0-rc.5.tar.gz::"
            "https://github.com/monstercameron/NextGenScriptingLanguage/archive/refs/tags/v0.9.0-rc.5.tar.gz\n"
            "\tsha256sums = " + self.digest + "\n"
            "\n"
            "pkgname = execute\n"
        )

    def test_verify_srcinfo_accepts_valid_metadata(self):
        fields = aur.verify_srcinfo(
            self.valid_srcinfo, "execute", "0.9.0rc5", require_checksums=True
        )
        self.assertEqual(fields["pkgver"], ["0.9.0rc5"])

    def test_verify_srcinfo_rejects_wrong_pkgver(self):
        bad = self.valid_srcinfo.replace("0.9.0rc5", "0.9.0_rc.5")
        with self.assertRaisesRegex(ValueError, "expected .SRCINFO pkgver"):
            aur.verify_srcinfo(bad, "execute", "0.9.0rc5", require_checksums=True)

    def test_verify_srcinfo_rejects_skip_when_checksums_required(self):
        bad = self.valid_srcinfo.replace(self.digest, "SKIP")
        with self.assertRaisesRegex(ValueError, "non-SHA256 checksum"):
            aur.verify_srcinfo(bad, "execute", "0.9.0rc5", require_checksums=True)

    def test_verify_srcinfo_rejects_unexpanded_tag(self):
        bad = self.valid_srcinfo.replace("0.9.0-rc.5.tar.gz", "${_tag}.tar.gz")
        with self.assertRaisesRegex(ValueError, "unexpanded _tag"):
            aur.verify_srcinfo(bad, "execute", "0.9.0rc5", require_checksums=True)

    def test_verify_srcinfo_checks_requested_arch_for_binary_package(self):
        srcinfo = (
            "pkgbase = execute-bin\n"
            "\tpkgver = 0.9.0rc5\n"
            "\tpkgrel = 1\n"
            "\tsource_x86_64 = execute-0.9.0-rc.5-linux-x64.tar.gz\n"
            "\tsource_aarch64 = execute-0.9.0-rc.5-linux-arm64.tar.gz\n"
            "\tsha256sums_x86_64 = " + self.digest + "\n"
            "\tsha256sums_aarch64 = SKIP\n"
            "\n"
            "pkgname = execute-bin\n"
        )
        aur.verify_srcinfo(
            srcinfo,
            "execute-bin",
            "0.9.0rc5",
            require_checksums=True,
            checksum_arches=["x86_64"],
        )
        with self.assertRaisesRegex(ValueError, "sha256sums_aarch64"):
            aur.verify_srcinfo(
                srcinfo,
                "execute-bin",
                "0.9.0rc5",
                require_checksums=True,
                checksum_arches=["x86_64", "aarch64"],
            )


class RenderTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="execute-aur-tag-")
        self.base = Path(self._tmp.name)
        self.root = self.base / "root"
        self.out = self.base / "out"
        self.version = release.version(REPO)
        self._make_fixture_root(self.version)
        self.linux_x64 = self.base / "linux-x64.tar.gz"
        self.linux_arm64 = self.base / "linux-arm64.tar.gz"
        self.source = self.base / "source.tar.gz"
        for path in (self.linux_x64, self.linux_arm64, self.source):
            path.write_bytes(b"fixture " + path.name.encode())

    def tearDown(self):
        self._tmp.cleanup()

    def _make_fixture_root(self, version: str):
        self.root.mkdir()
        (self.root / "Cargo.toml").write_text(
            '[package]\nname = "execute"\nversion = "' + version + '"\n'
        )
        (self.root / "Cargo.lock").write_text(
            'name = "execute"\nversion = "' + version + '"\n'
        )
        for name in aur.PACKAGES:
            dest = self.root / "packaging/aur" / name
            dest.mkdir(parents=True)
            shutil.copyfile(REPO / "packaging/aur" / name / "PKGBUILD", dest / "PKGBUILD")

    def test_render_rc5_pins_normalized_pkgver_and_verifies_srcinfo(self):
        aur.render(
            self.out,
            self.version,
            linux_x64=self.linux_x64,
            linux_arm64=self.linux_arm64,
            source=self.source,
            root=self.root,
            tags=[self.version],
            write_srcinfo=shutil.which("makepkg") is not None,
        )
        for name in aur.PACKAGES:
            text = (self.out / name / "PKGBUILD").read_text()
            self.assertEqual(read_pkgbuild_value(text, "_tag"), self.version)
            self.assertEqual(read_pkgbuild_value(text, "pkgver"), aur.arch_pkgver(self.version))
            if shutil.which("makepkg") is not None:
                self.assertTrue((self.out / name / ".SRCINFO").is_file())
        bin_text = (self.out / "execute-bin" / "PKGBUILD").read_text()
        self.assertNotIn("('SKIP')", bin_text)
        self.assertIn("sha256sums_x86_64=('", bin_text)
        src_text = (self.out / "execute" / "PKGBUILD").read_text()
        self.assertNotIn("sha256sums=('SKIP')", src_text)

    def test_render_allow_untagged_supports_pretag_validation(self):
        aur.render(
            self.out,
            self.version,
            linux_x64=self.linux_x64,
            source=self.source,
            root=self.root,
            tags=[],
            allow_untagged=True,
        )
        bin_text = (self.out / "execute-bin" / "PKGBUILD").read_text()
        self.assertEqual(read_pkgbuild_value(bin_text, "_tag"), self.version)
        self.assertEqual(read_pkgbuild_value(bin_text, "pkgver"), "0.9.0rc5")
        self.assertIn("sha256sums_aarch64=('SKIP')", bin_text)

    def test_render_refuses_a_version_without_a_git_tag(self):
        unreleased = "0.9.0-rc.99"
        shutil.rmtree(self.root)
        self._make_fixture_root(unreleased)
        with self.assertRaisesRegex(ValueError, "no git tag v" + unreleased):
            aur.render(
                self.out,
                unreleased,
                linux_x64=self.linux_x64,
                source=self.source,
                root=self.root,
                tags=aur.git_tags(REPO),
            )
        self.assertFalse((self.out / "execute-bin" / "PKGBUILD").exists())


class DebianPackagingTests(unittest.TestCase):
    def test_debian_files_exist_and_declare_expected_version(self):
        deb = REPO / "packaging/debian"
        for filename in ("control", "rules", "changelog", "copyright", "execute.install"):
            self.assertTrue((deb / filename).is_file(), filename)

        rules = deb / "rules"
        self.assertTrue(os.access(rules, os.X_OK), "packaging/debian/rules must be executable")
        self.assertIn("\tdh $@", rules.read_text())

        changelog = (deb / "changelog").read_text()
        self.assertTrue(changelog.startswith("execute (0.9.0~rc5-1) "))

        control = (deb / "control").read_text()
        self.assertIn("Source: execute", control)
        self.assertIn("Package: execute", control)
        self.assertIn("Build-Depends: debhelper-compat (= 13)", control)

        copyright_text = (deb / "copyright").read_text()
        self.assertIn("Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/", copyright_text)
        self.assertIn("License: Expat", copyright_text)

        install = (deb / "execute.install").read_text()
        self.assertIn("bin/execute usr/bin", install)
        self.assertIn("manifests usr/share/execute", install)
        self.assertIn("man/execute.1 usr/share/man/man1", install)


if __name__ == "__main__":
    unittest.main()
