#!/usr/bin/env python3
"""Unit tests for packaging/install_lifecycle_test.py and packaging/USER_STATE.md."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import stat
import sys
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
PACKAGING_DIR = ROOT / "packaging"
if str(PACKAGING_DIR) not in sys.path:
    sys.path.insert(0, str(PACKAGING_DIR))

import install_lifecycle_test as lifecycle  # noqa: E402


def _make_stage(
    root: Path,
    version: str,
    *,
    include_extras: bool = True,
    with_sidecars: bool = True,
    tamper_sidecar: bool = False,
    extra_manifest: str | None = None,
    skip_binary: str | None = None,
) -> Path:
    bin_dir = root / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    for binary in lifecycle.CORE_BINARIES:
        if binary == skip_binary:
            continue
        exe = bin_dir / binary
        exe.write_text(f"#!/bin/sh\necho '{binary} {version}'\n", encoding="utf-8")
        os.chmod(exe, 0o755)
        if with_sidecars and binary in lifecycle.HELPER_BINARIES:
            digest = hashlib.sha256(exe.read_bytes()).hexdigest()
            if tamper_sidecar:
                digest = "0" * 64
            (bin_dir / f"{binary}.sha256").write_text(
                f"{digest}  {binary}\n", encoding="utf-8"
            )

    manifests = root / "manifests"
    manifests.mkdir(parents=True, exist_ok=True)
    (manifests / "printf.json").write_text('{"name":"printf"}\n', encoding="utf-8")
    if extra_manifest is not None:
        (manifests / extra_manifest).write_text(
            '{"name":"legacy"}\n', encoding="utf-8"
        )

    if include_extras:
        for rel, _ in lifecycle.TARBALL_EXTRAS_MAP:
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"fixture {version} {rel}\n", encoding="utf-8")
    return root


def _make_archive(stage_dir: Path, archive_path: Path, top_name: str) -> Path:
    with tarfile.open(archive_path, mode="w:gz") as tar:
        for entry in sorted([stage_dir, *stage_dir.rglob("*")]):
            rel = entry.relative_to(stage_dir)
            arcname = top_name if str(rel) == "." else f"{top_name}/{rel.as_posix()}"
            tar.add(entry, arcname=arcname, recursive=False)
    return archive_path


class TestInstallLifecycle(unittest.TestCase):
    def test_profiles_and_distro_matrix_metadata(self) -> None:
        self.assertEqual(
            lifecycle.list_profiles(),
            ["arch", "ubuntu", "debian", "fedora", "tarball"],
        )
        for distro in (
            "arch",
            "ubuntu-22.04",
            "ubuntu-24.04",
            "ubuntu-26.04",
            "debian-12",
            "debian-13",
            "fedora",
            "tarball",
        ):
            plan = lifecycle.build_lifecycle_plan(distro)
            self.assertEqual(plan["schema"], lifecycle.SCHEMA)
            self.assertEqual(plan["distro"], distro)
            for key in ("install", "upgrade", "remove", "purge"):
                self.assertTrue(plan["commands"][key])

        arch_plan = lifecycle.build_lifecycle_plan("arch")
        self.assertTrue(arch_plan["pinned"])
        self.assertIn("@sha256:", arch_plan["image"])

    def test_semver_validation(self) -> None:
        self.assertEqual(lifecycle.validate_semver("0.9.0-rc.4"), "0.9.0-rc.4")
        self.assertEqual(lifecycle.validate_semver("1.2.3"), "1.2.3")
        for bad in ("", "0.9", "0.9.0-01", "v0.9.0", "0.9.0+build", "../evil"):
            with self.assertRaises(ValueError):
                lifecycle.validate_semver(bad)

    def test_full_lifecycle_all_profiles_without_purge(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            old_stage = _make_stage(
                base / "old", "0.9.0-rc.4", extra_manifest="legacy.json"
            )
            new_stage = _make_stage(base / "new", "0.9.0-rc.5")

            for profile in lifecycle.list_profiles():
                with self.subTest(profile=profile):
                    run_base = base / f"run-{profile}"
                    home = run_base / "home"
                    runtime = run_base / "runtime"
                    install = run_base / "install"
                    unrelated = home / ".config" / "unrelated.conf"
                    unrelated.parent.mkdir(parents=True, exist_ok=True)
                    unrelated.write_text("keep-me\n", encoding="utf-8")

                    report = lifecycle.run_lifecycle(
                        profile_name=profile,
                        old_payload=old_stage,
                        new_payload=new_stage,
                        old_version="0.9.0-rc.4",
                        new_version="0.9.0-rc.5",
                        install_root=install,
                        home_dir=home,
                        runtime_dir=runtime,
                        purge=False,
                        require_extras=True,
                    )
                    self.assertTrue(report["ok"], report["errors"])
                    self.assertEqual(
                        report["steps"]["version_check_old"]["versions"]["execute"],
                        "execute 0.9.0-rc.4",
                    )
                    self.assertEqual(
                        report["steps"]["version_check_new"]["versions"]["execute"],
                        "execute 0.9.0-rc.5",
                    )
                    self.assertTrue(report["steps"]["state_preserved_on_upgrade"]["ok"])
                    self.assertTrue(
                        report["steps"]["state_preserved_on_uninstall"]["ok"]
                    )
                    self.assertEqual(
                        report["steps"]["upgrade"]["removed_stale"],
                        [f"{lifecycle.get_profile(profile).manifests_rel}/legacy.json"],
                    )
                    self.assertEqual(report["steps"]["uninstall"]["remaining_files"], [])
                    self.assertNotIn("purge", report["steps"])

                    key_path = home / ".local/state/execute/what-if.key"
                    self.assertTrue(key_path.is_file())
                    self.assertEqual(stat.S_IMODE(key_path.stat().st_mode), 0o600)
                    self.assertTrue(unrelated.is_file())

    def test_full_lifecycle_all_profiles_with_purge(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            old_stage = _make_stage(base / "old", "0.9.0-rc.4")
            new_stage = _make_stage(base / "new", "0.9.0-rc.5")

            for profile in lifecycle.list_profiles():
                with self.subTest(profile=profile):
                    run_base = base / f"purge-{profile}"
                    home = run_base / "home"
                    runtime = run_base / "runtime"
                    install = run_base / "install"
                    unrelated = home / ".local/state/other/keep.txt"
                    unrelated.parent.mkdir(parents=True, exist_ok=True)
                    unrelated.write_text("do-not-delete\n", encoding="utf-8")

                    report = lifecycle.run_lifecycle(
                        profile_name=profile,
                        old_payload=old_stage,
                        new_payload=new_stage,
                        old_version="0.9.0-rc.4",
                        new_version="0.9.0-rc.5",
                        install_root=install,
                        home_dir=home,
                        runtime_dir=runtime,
                        uid=1000,
                        purge=True,
                        require_extras=True,
                    )
                    self.assertTrue(report["ok"], report["errors"])
                    self.assertTrue(report["steps"]["purge"]["ok"])
                    self.assertFalse((home / ".local/state/execute").exists())
                    self.assertFalse((runtime / "execute-1000").exists())
                    self.assertFalse((runtime / "execute-locks-1000").exists())
                    self.assertFalse((home / "checkpoints/demo").exists())
                    self.assertFalse((home / ".cache/execute-custom").exists())
                    self.assertFalse((home / "run-parts-state").exists())
                    self.assertTrue(unrelated.is_file())
                    self.assertTrue((home / ".config/execute/policy.json").is_file())

    def test_archive_extraction_and_system_mapping(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            old_stage = _make_stage(base / "old-stage", "0.9.0-rc.4")
            new_stage = _make_stage(base / "new-stage", "0.9.0-rc.5")
            old_tar = _make_archive(
                old_stage, base / "execute-0.9.0-rc.4-linux-x64.tar.gz", "execute-0.9.0-rc.4"
            )
            new_tar = _make_archive(
                new_stage, base / "execute-0.9.0-rc.5-linux-x64.tar.gz", "execute-0.9.0-rc.5"
            )

            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                rc = lifecycle.main(
                    [
                        "--profile",
                        "ubuntu",
                        "--archive-old",
                        str(old_tar),
                        "--archive-new",
                        str(new_tar),
                        "--old-version",
                        "0.9.0-rc.4",
                        "--new-version",
                        "0.9.0-rc.5",
                        "--purge",
                        "--require-extras",
                        "--json",
                    ]
                )
            self.assertEqual(rc, 0)
            payload = json.loads(stdout.getvalue())
            self.assertEqual(payload["schema"], lifecycle.SCHEMA)
            self.assertTrue(payload["ok"])
            self.assertIn(
                "usr/share/bash-completion/completions/execute",
                payload["steps"]["install"]["installed_files"],
            )

    def test_rejects_unsafe_archive_entries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            traversal = base / "traversal.tar.gz"
            with tarfile.open(traversal, mode="w:gz") as tar:
                data = b"evil"
                info = tarfile.TarInfo(name="../escape")
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
            with self.assertRaises(lifecycle.LifecycleError):
                lifecycle.extract_archive(traversal, base / "out-1")

            symlink_tar = base / "symlink.tar.gz"
            with tarfile.open(symlink_tar, mode="w:gz") as tar:
                info = tarfile.TarInfo(name="execute-0.9.0/bin/link")
                info.type = tarfile.SYMTYPE
                info.linkname = "/etc/passwd"
                tar.addfile(info)
            with self.assertRaises(lifecycle.LifecycleError):
                lifecycle.extract_archive(symlink_tar, base / "out-2")

    def test_version_mismatch_and_tampered_sidecar_and_missing_helper(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            old_stage = _make_stage(base / "old", "0.9.0-rc.4")
            new_stage = _make_stage(base / "new", "0.9.0-rc.5")
            report = lifecycle.run_lifecycle(
                profile_name="tarball",
                old_payload=old_stage,
                new_payload=new_stage,
                old_version="0.9.0-rc.99",
                new_version="0.9.0-rc.5",
                install_root=base / "i1",
                home_dir=base / "h1",
                runtime_dir=base / "r1",
            )
            self.assertFalse(report["ok"])
            self.assertFalse(report["steps"]["version_check_old"]["ok"])

            tampered = _make_stage(base / "tampered", "0.9.0-rc.4", tamper_sidecar=True)
            with self.assertRaises(lifecycle.LifecycleError):
                lifecycle.install_payload(
                    tampered, base / "i2", lifecycle.get_profile("tarball")
                )

            missing = _make_stage(
                base / "missing", "0.9.0-rc.4", skip_binary="execute-applet"
            )
            with self.assertRaises(lifecycle.LifecycleError):
                lifecycle.install_payload(
                    missing, base / "i3", lifecycle.get_profile("tarball")
                )

    def test_checkpoint_journal_compatibility_rules(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            cases = [
                ({"version": 1, "data": {}}, True),
                ({"version": 6, "data": {}}, True),
                ({"version": 7, "data": {}}, False),
                ({"version": 5, "data": {"kind": "graph"}}, True),
                ({"version": 6, "data": {"kind": "graph"}}, True),
                ({"version": 4, "data": {"kind": "graph"}}, False),
                ({"version": 7, "data": {"kind": "graph"}}, False),
                ({"version": True, "data": {}}, False),
            ]
            for idx, (doc, expected_ok) in enumerate(cases):
                ckpt = base / f"ckpt-{idx}"
                ckpt.mkdir()
                (ckpt / "journal.json").write_text(json.dumps(doc), encoding="utf-8")
                res = lifecycle.check_checkpoint_compatibility(ckpt)
                self.assertEqual(res["ok"], expected_ok, f"case {idx}: {doc} -> {res}")

    def test_uninstall_and_purge_refuse_symlinks_and_outside_roots(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            install = base / "install"
            bin_dir = install / "bin"
            bin_dir.mkdir(parents=True)
            secret = base / "secret.txt"
            secret.write_text("do-not-unlink\n", encoding="utf-8")
            link = bin_dir / "execute"
            os.symlink(secret, link)
            uninstall_res = lifecycle.uninstall_payload(install, ["bin/execute"])
            self.assertFalse(uninstall_res["ok"])
            self.assertTrue(secret.is_file())

            home = base / "home"
            home.mkdir()
            outside = base / "outside"
            outside.mkdir()
            state_link = home / "execute-link"
            os.symlink(outside, state_link)
            purge_res = lifecycle.purge_user_state([state_link, outside, home], [home])
            self.assertFalse(purge_res["ok"])
            self.assertEqual(len(purge_res["errors"]), 3)
            self.assertTrue(outside.is_dir())

    def test_container_plan_cli(self) -> None:
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            rc = lifecycle.main(
                ["--mode", "container-plan", "--distro", "ubuntu-24.04", "--json"]
            )
        self.assertEqual(rc, 0)
        plan = json.loads(stdout.getvalue())
        self.assertEqual(plan["distro"], "ubuntu-24.04")
        self.assertEqual(plan["profile"], "ubuntu")

    def test_user_state_doc_inventory_complete(self) -> None:
        doc_path = ROOT / "packaging" / "USER_STATE.md"
        self.assertTrue(doc_path.is_file())
        text = doc_path.read_text(encoding="utf-8")
        for token in (
            "what-if.key",
            "flags/",
            "values/",
            "debounce/",
            "daemon.sock",
            "no PID file",
            "execute-locks-",
            "--cache-dir",
            "journal.json",
            "completed.jsonl",
            "elements.jsonl",
            "graph.jsonl",
            "resolutions.jsonl",
            "state.json",
            "state.lock",
            "--purge",
        ):
            self.assertIn(token, text, f"USER_STATE.md missing {token!r}")


if __name__ == "__main__":
    unittest.main()
