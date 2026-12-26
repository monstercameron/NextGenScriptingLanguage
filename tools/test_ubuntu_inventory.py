#!/usr/bin/env python3
"""Regression checks for the Ubuntu script inventory tool (#415).

The tool writes one record per script (path, SHA-256, size, shebang, lexical
signals) with sorted, timestamp-free output. These checks run it over a small
synthetic tree written to a temporary directory, never over downloaded files.
"""

from __future__ import annotations

import hashlib
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import ubuntu_inventory


MOTD_SCRIPT = """#!/bin/sh
# synthetic motd fragment
printf 'Updates: %s\\n' "$(apt list --upgradable 2>/dev/null | wc -l)"
"""

DISPATCHER_SCRIPT = """#!/bin/bash
set -e
trap 'echo done' EXIT
systemctl restart example.service
"""

HEREDOC_SCRIPT = """#!/bin/sh
cat <<EOF | dpkg -l
snapshot notes
EOF
"""

FIXTURES = {
    "update-motd.d/50-updates": MOTD_SCRIPT,
    "NetworkManager/dispatcher.d/10-restart": DISPATCHER_SCRIPT,
    "cron.daily/30-snap": HEREDOC_SCRIPT,
}

EXPECTED_SIGNALS = {
    "update-motd.d/50-updates": ["apt", "command_substitution", "pipeline"],
    "NetworkManager/dispatcher.d/10-restart": ["systemctl", "trap"],
    # "snapshot" must not count as the snap command.
    "cron.daily/30-snap": ["dpkg", "heredoc", "pipeline"],
}

EXPECTED_SHEBANG = {
    "update-motd.d/50-updates": "sh",
    "NetworkManager/dispatcher.d/10-restart": "bash",
    "cron.daily/30-snap": "sh",
}


def write_tree(root: Path) -> None:
    for relative, body in FIXTURES.items():
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(body.encode("utf-8"))


class UbuntuInventoryTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name) / "scripts"
        self.root.mkdir()
        write_tree(self.root)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_one_record_per_file_with_expected_hash_and_signals(self) -> None:
        inventory = ubuntu_inventory.build_inventory(str(self.root))
        self.assertEqual(inventory["schema"], ubuntu_inventory.SCHEMA_VERSION)
        self.assertEqual(inventory["count"], len(FIXTURES))
        records = {record["path"]: record for record in inventory["files"]}
        self.assertEqual(sorted(records), sorted(FIXTURES))
        for relative, body in FIXTURES.items():
            record = records[relative]
            data = body.encode("utf-8")
            self.assertEqual(record["sha256"], hashlib.sha256(data).hexdigest())
            self.assertEqual(record["size"], len(data))
            self.assertEqual(record["shebang"], EXPECTED_SHEBANG[relative])
            self.assertEqual(record["signals"], EXPECTED_SIGNALS[relative], relative)

    def test_files_are_sorted_by_path(self) -> None:
        inventory = ubuntu_inventory.build_inventory(str(self.root))
        paths = [record["path"] for record in inventory["files"]]
        self.assertEqual(paths, sorted(paths))

    def test_second_run_is_byte_identical(self) -> None:
        first = ubuntu_inventory.render(ubuntu_inventory.build_inventory(str(self.root)))
        second = ubuntu_inventory.render(ubuntu_inventory.build_inventory(str(self.root)))
        self.assertEqual(first, second)

    def test_cli_json_output_matches_second_run(self) -> None:
        out_a = Path(self._tmp.name) / "a.json"
        out_b = Path(self._tmp.name) / "b.json"
        for out in (out_a, out_b):
            stdout = StringIO()
            with redirect_stdout(stdout):
                code = ubuntu_inventory.main(["--root", str(self.root), "--json", str(out)])
            self.assertEqual(code, 0)
            self.assertEqual(stdout.getvalue(), "")
        self.assertEqual(out_a.read_bytes(), out_b.read_bytes())
        parsed = json.loads(out_a.read_text(encoding="utf-8"))
        self.assertEqual(parsed["count"], len(FIXTURES))

    def test_output_has_no_absolute_paths(self) -> None:
        text = ubuntu_inventory.render(ubuntu_inventory.build_inventory(str(self.root)))
        self.assertNotIn(str(self.root), text)

    def test_missing_root_is_an_error(self) -> None:
        missing = os.path.join(self._tmp.name, "absent")
        stderr = StringIO()
        with redirect_stderr(stderr):
            code = ubuntu_inventory.main(["--root", missing])
        self.assertEqual(code, 2)
        self.assertIn("not a directory", stderr.getvalue())

    def test_symlinks_are_skipped(self) -> None:
        target = Path(self._tmp.name) / "outside.sh"
        target.write_text("#!/bin/sh\napt update\n", encoding="utf-8")
        link = self.root / "linked.sh"
        try:
            os.symlink(target, link)
        except (OSError, NotImplementedError):
            self.skipTest("symlinks need privilege on this platform")
        inventory = ubuntu_inventory.build_inventory(str(self.root))
        self.assertNotIn("linked.sh", [record["path"] for record in inventory["files"]])

    def test_non_shell_shebang_is_reported(self) -> None:
        self.assertEqual(ubuntu_inventory.shebang_of("#!/usr/bin/env python3\nprint(1)\n"), "python3")
        self.assertIsNone(ubuntu_inventory.shebang_of("echo no shebang\n"))


class UbuntuCorpusInventoryTest(unittest.TestCase):
    INVENTORY_PATH = ROOT / "docs" / "ubuntu-inventory.json"
    MANIFESTS_DIR = ROOT / "manifests"

    def _load(self) -> dict:
        return json.loads(self.INVENTORY_PATH.read_text(encoding="utf-8"))

    def test_checked_in_corpus_passes_verification(self) -> None:
        errors = ubuntu_inventory.verify_inventory(
            str(self.INVENTORY_PATH),
            manifests_dir=str(self.MANIFESTS_DIR),
        )
        self.assertEqual(errors, [])

    def test_corpus_size_stratification_and_honesty_invariants(self) -> None:
        inv = self._load()
        summary = ubuntu_inventory.summarize_inventory(inv)
        self.assertEqual(inv["release"], "24.04")
        self.assertEqual(inv["codename"], "noble")
        self.assertEqual(inv["status"], "spec-pinned-unexecuted")
        self.assertGreaterEqual(summary["total_targets"], 50)
        self.assertEqual(summary["first_sample_count"], 20)
        self.assertEqual(summary["live_verified_count"], 0)
        self.assertFalse(inv["provenance"]["live_container_verified"])
        self.assertFalse(inv["provenance"]["sha256_populated"])
        self.assertEqual(inv["provenance"]["case_json_ports_completed"], 0)

        # Stratified across surfaces, dialects, readiness, and every family.
        self.assertGreater(summary["by_surface"]["server"], 0)
        self.assertGreater(summary["by_surface"]["desktop"], 0)
        self.assertGreater(summary["by_surface"]["shared"], 0)
        self.assertGreater(summary["by_dialect"]["dash"], 0)
        self.assertGreater(summary["by_dialect"]["bash"], 0)
        self.assertGreater(summary["by_readiness"]["ready"], 0)
        self.assertGreater(summary["by_readiness"]["partial"], 0)
        self.assertGreater(summary["by_readiness"]["blocked"], 0)
        self.assertGreaterEqual(len(summary["by_family"]), 10)
        for family, counts in summary["by_family"].items():
            self.assertGreaterEqual(
                counts["first_sample"],
                1,
                f"family {family!r} should have at least one first_sample target",
            )

    def test_all_required_applets_exist_in_manifests(self) -> None:
        manifest_names = ubuntu_inventory.load_manifest_names(str(self.MANIFESTS_DIR))
        inv = self._load()
        for target in inv["targets"]:
            for applet in target["required_applets"]:
                self.assertIn(applet, manifest_names, f"{target['id']} references unknown applet {applet}")

    def test_checked_in_corpus_is_canonical_and_deterministic(self) -> None:
        raw = self.INVENTORY_PATH.read_text(encoding="utf-8")
        inv = json.loads(raw)
        self.assertEqual(raw, ubuntu_inventory.render(inv))
        report_a = ubuntu_inventory.markdown_report(inv)
        report_b = ubuntu_inventory.markdown_report(inv)
        self.assertEqual(report_a, report_b)
        self.assertIn("spec-pinned-unexecuted", report_a)
        self.assertIn("First Sample (20 Targets)", report_a)

    def test_verify_inventory_rejects_fabricated_unexecuted_hash_and_unknown_applet(self) -> None:
        inv = self._load()
        inv["targets"][0]["sha256"] = "0" * 64
        inv["targets"][0]["required_applets"] = sorted(
            set(inv["targets"][0]["required_applets"]) | {"does.not.exist"}
        )
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.json"
            bad.write_text(ubuntu_inventory.render(inv), encoding="utf-8")
            errors = ubuntu_inventory.verify_inventory(str(bad), manifests_dir=str(self.MANIFESTS_DIR))
        joined = "\n".join(errors)
        self.assertIn("sha256=null", joined)
        self.assertIn("does.not.exist", joined)

    def test_cli_check_mode_passes_and_fails_cleanly(self) -> None:
        stdout = StringIO()
        stderr = StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            code = ubuntu_inventory.main(
                ["--check", str(self.INVENTORY_PATH), "--manifests", str(self.MANIFESTS_DIR)]
            )
        self.assertEqual(code, 0, stderr.getvalue())
        self.assertIn("Ubuntu inventory passed:", stdout.getvalue())
        self.assertIn("20 first-sample", stdout.getvalue())

        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.json"
            bad.write_text('{"format": "wrong"}\n', encoding="utf-8")
            err_buf = StringIO()
            with redirect_stderr(err_buf):
                bad_code = ubuntu_inventory.main(["--check", str(bad)])
        self.assertEqual(bad_code, 1)
        self.assertIn("format must be", err_buf.getvalue())

    def test_cli_markdown_mode_is_deterministic(self) -> None:
        out_a = StringIO()
        out_b = StringIO()
        with redirect_stdout(out_a):
            code_a = ubuntu_inventory.main(["--markdown", str(self.INVENTORY_PATH)])
        with redirect_stdout(out_b):
            code_b = ubuntu_inventory.main(["--markdown", str(self.INVENTORY_PATH)])
        self.assertEqual(code_a, 0)
        self.assertEqual(code_b, 0)
        self.assertEqual(out_a.getvalue(), out_b.getvalue())
        self.assertIn("# Ubuntu 24.04 LTS (noble) Target Corpus Report", out_a.getvalue())
        self.assertIn("## Open Capability Gaps", out_a.getvalue())


if __name__ == "__main__":
    unittest.main()
