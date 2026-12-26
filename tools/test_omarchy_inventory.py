"""Tests for Omarchy inventory scanning, drift detection, and docs/omarchy-inventory.json.

Run with: python3 -m unittest -v tools/test_omarchy_inventory.py
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import port_compare  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
INVENTORY_PATH = ROOT / "docs" / "omarchy-inventory.json"
PORTS_DIR = ROOT / "examples" / "omarchy-ports"

MIT_HEADER = (
    "#!/bin/bash\n"
    "#\n"
    "# Copied from the Omarchy project (https://github.com/omacom/omarchy, release v4.0.4,\n"
    "# commit c668141e9c42b13c80c9ca4ea108e11708c5e8a5), bin/demo.\n"
    "# Copyright (c) David Heinemeier Hansson. Licensed under the MIT License; see\n"
    "# ../LICENSE. The Execute port of this script is port.program in this directory.\n"
    "#\n"
)


class ScanOmarchyBinTests(unittest.TestCase):
    def test_classifies_scripts_and_binaries_and_normalizes_crlf(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            target_dir = root / "targets"
            bin_dir.mkdir()
            target_dir.mkdir()

            bash_lf = b"#!/bin/bash\necho hi\n"
            bash_crlf = b"#!/bin/bash\r\necho hi\r\n"
            sh_script = b"#!/usr/bin/env sh\nprintf 'ok\\n'\n"
            py_script = b"#!/usr/bin/env -S python3 -u\nprint('ok')\n"
            elf_bin = b"\x7fELF\x02\x01\x01\x00" + b"\x00" * 16
            other_text = b"plain text without shebang\n"
            subdir = bin_dir / "nested"
            subdir.mkdir()

            (bin_dir / "cmd-bash-lf").write_bytes(bash_lf)
            (bin_dir / "cmd-bash-crlf").write_bytes(bash_crlf)
            (bin_dir / "cmd-sh").write_bytes(sh_script)
            (bin_dir / "cmd-py").write_bytes(py_script)
            (bin_dir / "cmd-bin").write_bytes(elf_bin)
            (bin_dir / "cmd-other").write_bytes(other_text)

            # Valid symlink to regular file should be followed; broken symlink skipped.
            real_target = target_dir / "cmd-link"
            real_target.write_bytes(b"#!/usr/bin/env bash\necho linked\n")
            (bin_dir / "cmd-link").symlink_to(real_target)
            (bin_dir / "cmd-broken").symlink_to(target_dir / "does-not-exist")

            inv = port_compare.scan_omarchy_bin(bin_dir, release_tag="test-1", commit="a" * 40)

            self.assertEqual(inv["version"], 1)
            self.assertEqual(inv["release_tag"], "test-1")
            self.assertEqual(inv["commit"], "a" * 40)
            self.assertEqual(inv["command_count"], 7)

            by_path = {entry["path"]: entry for entry in inv["commands"]}
            self.assertEqual(
                [entry["path"] for entry in inv["commands"]],
                sorted(by_path.keys()),
            )
            self.assertNotIn("bin/cmd-broken", by_path)
            self.assertNotIn("bin/nested", by_path)

            # LF and CRLF variants produce identical digest, bytes, and line counts.
            self.assertEqual(by_path["bin/cmd-bash-lf"]["sha256"], by_path["bin/cmd-bash-crlf"]["sha256"])
            self.assertEqual(by_path["bin/cmd-bash-lf"]["bytes"], by_path["bin/cmd-bash-crlf"]["bytes"])
            self.assertEqual(by_path["bin/cmd-bash-lf"]["lines"], 2)
            self.assertEqual(by_path["bin/cmd-bash-crlf"]["lines"], 2)

            self.assertEqual(by_path["bin/cmd-bash-lf"]["kind"], "bash")
            self.assertEqual(by_path["bin/cmd-link"]["kind"], "bash")
            self.assertEqual(by_path["bin/cmd-sh"]["kind"], "sh")
            self.assertEqual(by_path["bin/cmd-py"]["kind"], "python")
            self.assertEqual(by_path["bin/cmd-bin"]["kind"], "binary")
            self.assertEqual(by_path["bin/cmd-bin"]["lines"], 0)
            self.assertEqual(by_path["bin/cmd-bin"]["sha256"], hashlib.sha256(elf_bin).hexdigest())
            self.assertEqual(by_path["bin/cmd-other"]["kind"], "other")
            self.assertEqual(by_path["bin/cmd-other"]["shebang"], "")

            self.assertEqual(inv["kinds"], {"bash": 3, "binary": 1, "other": 1, "python": 1, "sh": 1})

            # Deterministic across repeated scans and JSON round-trip.
            inv_second = port_compare.scan_omarchy_bin(bin_dir, release_tag="test-1", commit="a" * 40)
            rendered = port_compare.render_inventory_json(inv)
            self.assertEqual(rendered, port_compare.render_inventory_json(inv_second))
            self.assertEqual(json.loads(rendered), inv)

    def test_missing_directory_raises_value_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                port_compare.scan_omarchy_bin(Path(tmp) / "missing")


class DiffInventoryTests(unittest.TestCase):
    def test_detects_added_removed_changed_unchanged_and_affected_ports(self):
        with tempfile.TemporaryDirectory() as tmp:
            ports_dir = Path(tmp) / "ports"
            ports_dir.mkdir()

            # Port 1: changed upstream, original.sh still matches old version (stale).
            changed_port = ports_dir / "cmd-changed"
            changed_port.mkdir()
            (changed_port / "original.sh").write_text(MIT_HEADER + "\necho old\n", encoding="utf-8")
            (changed_port / "port.program").write_text("// stub\n", encoding="utf-8")

            # Port 2: changed upstream, original.sh already updated to match live.
            ahead_port = ports_dir / "cmd-ahead"
            ahead_port.mkdir()
            live_ahead_body = b"#!/bin/bash\n\necho live\n"
            (ahead_port / "original.sh").write_text(MIT_HEADER + "\necho live\n", encoding="utf-8")
            (ahead_port / "port.program").write_text("// stub\n", encoding="utf-8")

            # Port 3: removed upstream.
            removed_port = ports_dir / "cmd-removed"
            removed_port.mkdir()
            (removed_port / "original.sh").write_text(MIT_HEADER + "\necho gone\n", encoding="utf-8")

            # Port 4: top-level .program whose command is unchanged.
            (ports_dir / "cmd-same.program").write_text("// stub\n", encoding="utf-8")

            pinned = {
                "release_tag": "v1.0.0",
                "commit": "1" * 40,
                "commands": [
                    {"path": "bin/cmd-same", "sha256": "aaa"},
                    {"path": "bin/cmd-changed", "sha256": "bbb"},
                    {"path": "bin/cmd-ahead", "sha256": "ccc"},
                    {"path": "bin/cmd-removed", "sha256": "ddd"},
                ],
            }
            live = {
                "release_tag": "v2.0.0",
                "commit": "2" * 40,
                "commands": [
                    {"path": "bin/cmd-same", "sha256": "aaa"},
                    {"path": "bin/cmd-changed", "sha256": "BBB"},
                    {"path": "bin/cmd-ahead", "sha256": hashlib.sha256(live_ahead_body).hexdigest()},
                    {"path": "bin/cmd-added", "sha256": "eee"},
                ],
            }

            diff = port_compare.diff_inventory(pinned, live, ports_dir=ports_dir)

            self.assertEqual(diff["pinned_count"], 4)
            self.assertEqual(diff["live_count"], 4)
            self.assertEqual(diff["added"], ["bin/cmd-added"])
            self.assertEqual(diff["removed"], ["bin/cmd-removed"])
            self.assertEqual(diff["changed"], ["bin/cmd-ahead", "bin/cmd-changed"])
            self.assertEqual(diff["unchanged"], ["bin/cmd-same"])
            # 4 drifted out of 5 unique commands = 0.8
            self.assertAlmostEqual(diff["drift_ratio"], 0.8)

            affected = {entry["command"]: entry for entry in diff["affected_ports"]}
            self.assertEqual(set(affected.keys()), {"cmd-ahead", "cmd-changed", "cmd-removed"})
            self.assertEqual(affected["cmd-changed"]["reason"], "changed")
            self.assertEqual(affected["cmd-changed"]["status"], "stale")
            self.assertFalse(affected["cmd-changed"]["original_matches_live"])
            self.assertEqual(affected["cmd-ahead"]["reason"], "changed")
            self.assertTrue(affected["cmd-ahead"]["original_matches_live"])
            self.assertEqual(affected["cmd-removed"]["reason"], "removed")
            self.assertFalse(affected["cmd-removed"]["original_matches_live"])

    def test_empty_inventories_have_zero_drift(self):
        diff = port_compare.diff_inventory({"commands": []}, {"commands": []}, ports_dir=None)
        self.assertEqual(diff["drift_ratio"], 0.0)
        self.assertEqual(diff["added"], [])
        self.assertEqual(diff["removed"], [])
        self.assertEqual(diff["changed"], [])
        self.assertEqual(diff["unchanged"], [])
        self.assertEqual(diff["affected_ports"], [])

    def test_strip_mit_header_preserves_scripts_without_license_header(self):
        raw = b"#!/bin/bash\r\n# Regular comment\r\necho hi\r\n"
        self.assertEqual(
            port_compare.strip_mit_header(raw),
            b"#!/bin/bash\n# Regular comment\necho hi\n",
        )


class CheckInventoryCliTests(unittest.TestCase):
    def test_cli_reports_drift_json_and_writes_refreshed_inventory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            ports_dir = root / "ports"
            bin_dir.mkdir()
            ports_dir.mkdir()
            (bin_dir / "omarchy-a").write_bytes(b"#!/bin/bash\necho v1\n")
            (bin_dir / "omarchy-b").write_bytes(b"#!/bin/bash\necho new\n")

            pinned_path = root / "inventory.json"
            pinned = port_compare.scan_omarchy_bin(bin_dir, release_tag="v1", commit="1" * 40)
            pinned["commands"] = [c for c in pinned["commands"] if c["path"] == "bin/omarchy-a"]
            pinned["command_count"] = 1
            pinned_path.write_text(port_compare.render_inventory_json(pinned), encoding="utf-8")

            # Mutate omarchy-a to create changed + added drift.
            (bin_dir / "omarchy-a").write_bytes(b"#!/bin/bash\necho v2\n")
            port_a = ports_dir / "omarchy-a"
            port_a.mkdir()
            (port_a / "original.sh").write_text(MIT_HEADER + "echo v1\n", encoding="utf-8")

            # Check mode returns 1 when drift is detected and outputs valid JSON.
            buf = io.StringIO()
            with redirect_stdout(buf):
                code = port_compare.main([
                    "--check-inventory",
                    "--inventory", str(pinned_path),
                    "--upstream-bin", str(bin_dir),
                    "--ports", str(ports_dir),
                    "--json",
                ])
            self.assertEqual(code, 1)
            payload = json.loads(buf.getvalue())
            self.assertEqual(payload["added"], ["bin/omarchy-b"])
            self.assertEqual(payload["changed"], ["bin/omarchy-a"])
            self.assertEqual(len(payload["affected_ports"]), 1)

            # Refresh mode writes deterministic inventory JSON and exits 0.
            out_path = root / "refreshed.json"
            buf = io.StringIO()
            with redirect_stdout(buf):
                code = port_compare.main([
                    "--check-inventory",
                    "--inventory", str(pinned_path),
                    "--upstream-bin", str(bin_dir),
                    "--ports", str(ports_dir),
                    "--release-tag", "v2",
                    "--commit", "2" * 40,
                    "--write-inventory", str(out_path),
                    "--json",
                ])
            self.assertEqual(code, 0)
            refreshed = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(refreshed["release_tag"], "v2")
            self.assertEqual(refreshed["commit"], "2" * 40)
            self.assertEqual(refreshed["command_count"], 2)

            # Re-checking against the refreshed inventory reports zero drift and exits 0.
            buf = io.StringIO()
            with redirect_stdout(buf):
                code = port_compare.main([
                    "--check-inventory",
                    "--inventory", str(out_path),
                    "--upstream-bin", str(bin_dir),
                    "--ports", str(ports_dir),
                ])
            self.assertEqual(code, 0)
            self.assertIn("drift_ratio: 0.000000", buf.getvalue())

    def test_check_port_freshness_detects_changed_and_removed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            port = root / "omarchy-demo"
            bin_dir.mkdir()
            port.mkdir()
            (port / "original.sh").write_text(MIT_HEADER + "\necho same\n", encoding="utf-8")

            # Missing upstream command.
            self.assertIn("removed", port_compare.check_port_freshness(port, bin_dir))

            # Matching upstream command (even with CRLF upstream).
            (bin_dir / "omarchy-demo").write_bytes(b"#!/bin/bash\r\n\r\necho same\r\n")
            self.assertIsNone(port_compare.check_port_freshness(port, bin_dir))

            # Modified upstream command.
            (bin_dir / "omarchy-demo").write_bytes(b"#!/bin/bash\n\necho drifted\n")
            self.assertIn("changed", port_compare.check_port_freshness(port, bin_dir))


class PinnedInventoryValidationTests(unittest.TestCase):
    def test_pinned_inventory_schema_and_v4_0_4_pin(self):
        inv = json.loads(INVENTORY_PATH.read_text(encoding="utf-8"))
        self.assertEqual(inv["version"], 1)
        self.assertEqual(inv["release_tag"], "v4.0.4")
        self.assertEqual(inv["commit"], "c668141e9c42b13c80c9ca4ea108e11708c5e8a5")
        self.assertEqual(inv["command_count"], 444)
        self.assertEqual(len(inv["commands"]), 444)

        paths = [entry["path"] for entry in inv["commands"]]
        self.assertEqual(len(set(paths)), 444)
        for entry in inv["commands"]:
            self.assertTrue(entry["path"].startswith("bin/"))
            self.assertEqual(len(entry["sha256"]), 64)
            int(entry["sha256"], 16)
            self.assertIsInstance(entry["lines"], int)
            self.assertGreaterEqual(entry["lines"], 0)
            self.assertIsInstance(entry["bytes"], int)
            self.assertGreaterEqual(entry["bytes"], 0)

        # Round-trip diff against itself yields zero drift and zero affected ports.
        self_diff = port_compare.diff_inventory(inv, inv, ports_dir=PORTS_DIR)
        self.assertEqual(self_diff["drift_ratio"], 0.0)
        self.assertEqual(self_diff["added"], [])
        self.assertEqual(self_diff["removed"], [])
        self.assertEqual(self_diff["changed"], [])
        self.assertEqual(len(self_diff["unchanged"]), 444)
        self.assertEqual(self_diff["affected_ports"], [])


if __name__ == "__main__":
    unittest.main()
