"""Tests for tools/migration_tags.py. Run with: python3 -m unittest -v tools/test_migration_tags.py"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(Path(__file__).resolve().parent))

import migration_tags as mt  # noqa: E402

FIXTURES = ROOT / "tests" / "fixtures" / "migration-tags"
GOLDEN_PATH = FIXTURES / "golden.json"
SUMMARIES_PATH = FIXTURES / "summaries.json"

REQUIRED_TAG_FAMILIES = {
    "sudo",
    "pam",
    "boot",
    "systemd-unit",
    "reboot-required",
    "package-install",
    "package-remove",
    "rm-recursive",
    "network",
    "writes:/etc",
    "writes:/boot",
    "writes:/usr",
    "writes:/var",
    "writes:/opt",
}

EXPECTED_ACCEPTED = {
    "plain_copy.sh",
    "pkg_add_tools.sh",
    "systemd_enable_bluetooth.sh",
    "initramfs_luks.sh",
    "echo_only_notice.sh",
}

EXPECTED_CONTRADICTIONS = {
    "pam_lid_gate.sh",
    "pam_u2f_config.sh",
    "systemd_restart_network.sh",
    "pacman_remove_orphans.sh",
    "limine_cmdline.sh",
    "git_clone_plugins.sh",
    "user_cache_cleanup.sh",
    "systemd_daemon_reload_reboot.sh",
}


class FixtureGoldenTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.golden = json.loads(GOLDEN_PATH.read_text(encoding="utf-8"))
        cls.summaries = json.loads(SUMMARIES_PATH.read_text(encoding="utf-8"))["summaries"]

    def test_golden_fixture_has_40_migrations_covering_all_tag_families(self):
        fixture_files = sorted(p.name for p in FIXTURES.glob("*.sh"))
        self.assertEqual(len(fixture_files), 40)
        self.assertEqual(fixture_files, sorted(self.golden.keys()))

        seen_tags = set()
        seen_risks = set()
        for expected in self.golden.values():
            seen_tags.update(expected["tags"])
            seen_risks.add(expected["risk_floor"])

        self.assertTrue(
            REQUIRED_TAG_FAMILIES.issubset(seen_tags),
            f"missing tag families: {sorted(REQUIRED_TAG_FAMILIES - seen_tags)}",
        )
        self.assertTrue(any(tag.startswith("user-config:") for tag in seen_tags))
        self.assertEqual(seen_risks, set(mt.RISK_CLASSES))

    def test_fixture_tags_risk_and_affected_match_golden(self):
        for name, expected in self.golden.items():
            with self.subTest(fixture=name):
                record = mt.review_record(FIXTURES / name)
                self.assertEqual(record["tags"], expected["tags"])
                self.assertEqual(record["risk_floor"], expected["risk_floor"])
                self.assertEqual(record["risk_class"], expected["risk_floor"])
                self.assertEqual(record["affected"], expected["affected"])
                self.assertEqual(record["summary_source"], "echo-title")
                self.assertIsNone(record["fallback_reason"])
                self.assertTrue(record["summary"])

    def test_record_is_keyed_by_file_sha256(self):
        path = FIXTURES / "pam_lid_gate.sh"
        record = mt.review_record(path)
        self.assertEqual(record["sha256"], hashlib.sha256(path.read_bytes()).hexdigest())
        self.assertEqual(record["name"], "pam_lid_gate.sh")
        self.assertEqual(record["title"], "Gate fingerprint sign-in on the lid")
        self.assertEqual(record["summary"], "Gate fingerprint sign-in on the lid")

    def test_main_emits_protocol_report_keyed_by_sha(self):
        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer):
            self.assertEqual(mt.main([str(FIXTURES)]), 0)
        report = json.loads(buffer.getvalue())
        self.assertEqual(report["protocol"], "execute.migration-review/1")
        self.assertEqual(report["counts"]["total"], 40)
        self.assertEqual(report["counts"]["contradictions"], 0)
        self.assertEqual(report["counts"]["fallbacks"], 0)
        self.assertEqual(sum(report["counts"]["by_risk_class"].values()), 40)
        migrations = report["migrations"]
        self.assertEqual(len(migrations), 40)
        for key, record in migrations.items():
            self.assertEqual(key, record["sha256"])

    def test_main_records_format_flag(self):
        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer):
            self.assertEqual(mt.main(["--format", "records", str(FIXTURES)]), 0)
        records = json.loads(buffer.getvalue())
        self.assertEqual(len(records), 40)
        for key, record in records.items():
            self.assertEqual(key, record["sha256"])

    def test_stage2_contradiction_fallback_on_fixture_summaries(self):
        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer):
            self.assertEqual(
                mt.main(["--summaries", str(SUMMARIES_PATH), str(FIXTURES)]),
                0,
            )
        report = json.loads(buffer.getvalue())
        self.assertEqual(report["protocol"], "execute.migration-review/1")
        self.assertEqual(report["counts"]["contradictions"], len(EXPECTED_CONTRADICTIONS))
        self.assertEqual(report["counts"]["fallbacks"], len(EXPECTED_CONTRADICTIONS))

        by_name = {rec["name"]: rec for rec in report["migrations"].values()}
        for name in EXPECTED_ACCEPTED:
            with self.subTest(accepted=name):
                rec = by_name[name]
                self.assertEqual(rec["summary_source"], "model")
                self.assertIsNone(rec["fallback_reason"])
                self.assertEqual(rec["contradictions"], [])
                self.assertEqual(rec["summary"], self.summaries[name]["effect"])

        # Model may raise risk_class above the deterministic floor.
        self.assertEqual(by_name["systemd_enable_bluetooth.sh"]["risk_floor"], "none")
        self.assertEqual(by_name["systemd_enable_bluetooth.sh"]["risk_class"], "system-config")

        for name in EXPECTED_CONTRADICTIONS:
            with self.subTest(contradiction=name):
                rec = by_name[name]
                expected_title = mt.extract_title((FIXTURES / name).read_text(encoding="utf-8"))
                self.assertEqual(rec["summary_source"], "echo-title")
                self.assertEqual(rec["fallback_reason"], "contradiction")
                self.assertTrue(rec["contradictions"])
                self.assertEqual(rec["summary"], expected_title)
                self.assertEqual(rec["title"], expected_title)
                self.assertEqual(rec["risk_class"], rec["risk_floor"])

    def test_sha256_keyed_summary_does_not_apply_after_file_change(self):
        with tempfile.TemporaryDirectory() as tmp:
            mig = Path(tmp) / "01-test.sh"
            mig.write_text('#!/bin/bash\necho "Original title"\nsudo pacman -S foo\n', encoding="utf-8")
            old_sha = hashlib.sha256(mig.read_bytes()).hexdigest()
            summaries = {
                old_sha: {
                    "title": "Install foo",
                    "effect": "Installs package foo using pacman.",
                    "reboot_needed": False,
                    "user_visible": False,
                    "risk_class": "package-change",
                }
            }
            unchanged = mt.review_paths([mig], summaries=summaries)
            rec = unchanged["migrations"][old_sha]
            self.assertEqual(rec["summary_source"], "model")

            mig.write_text('#!/bin/bash\necho "Modified title"\nsudo pacman -S foo bar\n', encoding="utf-8")
            new_sha = hashlib.sha256(mig.read_bytes()).hexdigest()
            changed = mt.review_paths([mig], summaries=summaries)
            self.assertNotIn(old_sha, changed["migrations"])
            self.assertEqual(changed["migrations"][new_sha]["summary_source"], "echo-title")
            self.assertEqual(changed["migrations"][new_sha]["summary"], "Modified title")


class PendingReviewTests(unittest.TestCase):
    def test_review_pending_from_run_parts_pending_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "pending.json"
            pending_names = ["pam_lid_gate.sh", "pkg_add_tools.sh", "plain_copy.sh"]
            state.write_text(
                json.dumps(
                    {
                        "protocol": "execute.run-parts/1",
                        "directory": str(FIXTURES),
                        "pending": pending_names,
                    }
                ),
                encoding="utf-8",
            )
            summaries = json.loads(SUMMARIES_PATH.read_text(encoding="utf-8"))["summaries"]
            report = mt.review_pending(FIXTURES, state, summaries=summaries)
            self.assertEqual(report["protocol"], "execute.migration-review/1")
            self.assertEqual(report["directory"], str(FIXTURES))
            self.assertEqual(report["pending"], pending_names)
            self.assertEqual(report["counts"]["total"], 3)
            self.assertEqual(report["counts"]["contradictions"], 1)
            self.assertEqual(report["counts"]["by_risk_class"]["boot-or-auth-sensitive"], 1)
            self.assertEqual(report["counts"]["by_risk_class"]["package-change"], 1)
            self.assertEqual(report["counts"]["by_risk_class"]["user-config-only"], 1)
            for sha, rec in report["migrations"].items():
                self.assertEqual(sha, rec["sha256"])

    def test_review_pending_from_run_parts_state_json_and_cli_stdin(self):
        with tempfile.TemporaryDirectory() as tmp:
            migrations = Path(tmp) / "migrations"
            migrations.mkdir()
            (migrations / "01-done.sh").write_text('#!/bin/bash\necho "Already run"\n', encoding="utf-8")
            (migrations / "02-todo.sh").write_text(
                '#!/bin/bash\necho "Restart sshd"\nsudo systemctl restart sshd.service\n',
                encoding="utf-8",
            )
            done_sha = hashlib.sha256((migrations / "01-done.sh").read_bytes()).hexdigest()
            state_dir = Path(tmp) / "state"
            state_dir.mkdir()
            (state_dir / "state.json").write_text(
                json.dumps({"01-done.sh": done_sha}),
                encoding="utf-8",
            )

            report = mt.review_pending(migrations, state_dir)
            self.assertEqual(report["pending"], ["02-todo.sh"])
            self.assertEqual(report["counts"]["total"], 1)
            rec = next(iter(report["migrations"].values()))
            self.assertEqual(rec["name"], "02-todo.sh")
            self.assertEqual(rec["affected"]["services"], ["sshd.service"])

            # Verify --pending-review CLI accepts run-parts --pending JSON on stdin.
            pending_json = json.dumps(
                {
                    "protocol": "execute.run-parts/1",
                    "directory": str(migrations),
                    "pending": ["02-todo.sh"],
                }
            )
            stdout_buf = io.StringIO()
            old_stdin = sys.stdin
            try:
                sys.stdin = io.StringIO(pending_json)
                with contextlib.redirect_stdout(stdout_buf):
                    rc = mt.main(["--pending-review", str(migrations), "--state", "-"])
            finally:
                sys.stdin = old_stdin
            self.assertEqual(rc, 0)
            cli_report = json.loads(stdout_buf.getvalue())
            self.assertEqual(cli_report["pending"], ["02-todo.sh"])
            self.assertEqual(cli_report["migrations"], report["migrations"])

    def test_review_pending_missing_state_treats_all_as_pending(self):
        with tempfile.TemporaryDirectory() as tmp:
            migrations = Path(tmp) / "migrations"
            migrations.mkdir()
            (migrations / "01-a.sh").write_text('#!/bin/bash\necho "A"\n', encoding="utf-8")
            (migrations / "02-b.sh").write_text('#!/bin/bash\necho "B"\n', encoding="utf-8")
            report = mt.review_pending(migrations, Path(tmp) / "absent.json")
            self.assertEqual(report["pending"], ["01-a.sh", "02-b.sh"])
            self.assertEqual(report["counts"]["total"], 2)


class SnippetTests(unittest.TestCase):
    def test_comments_and_heredoc_bodies_add_no_tags(self):
        text = "# sudo pacman -Rns linux\ncat <<'EOF'\nsudo rm -rf /etc\nEOF\necho done\n"
        self.assertEqual(mt.scan_text(text), [])

    def test_echo_mentioning_sudo_and_pam_adds_no_tags(self):
        text = '#!/bin/bash\necho "No sudo or pam_fprintd edits here"\n'
        self.assertEqual(mt.scan_text(text), [])

    def test_redirect_to_pam_still_tags_pam(self):
        text = 'echo "auth sufficient pam_u2f.so" > /etc/pam.d/sudo\n'
        self.assertEqual(mt.scan_text(text), ["pam", "writes:/etc"])

    def test_package_remove_and_install(self):
        self.assertEqual(mt.scan_text("pacman -Rns foo\n"), ["package-remove"])
        self.assertEqual(mt.scan_text("pacman -Syu bar\n"), ["package-install"])
        self.assertEqual(mt.risk_floor(["package-remove"]), "package-change")

    def test_recursive_rm_systemd_network_and_reboot(self):
        tags = mt.scan_text(
            "rm -rf ~/.cache/x\nsystemctl restart foo\ncurl -fsSL https://example.invalid\nreboot\n"
        )
        self.assertEqual(
            tags,
            ["network", "reboot-required", "rm-recursive", "systemd-unit", "user-config:~/.cache"],
        )

    def test_write_targets_by_top_directory(self):
        self.assertEqual(mt.scan_text("echo x > /usr/share/foo\n"), ["writes:/usr"])
        self.assertEqual(mt.scan_text("cp /etc/hosts /tmp/hosts\n"), [])
        self.assertEqual(mt.scan_text("cp src /var/lib/foo\n"), ["writes:/var"])

    def test_sed_without_in_place_does_not_write(self):
        self.assertEqual(mt.scan_text("sed 's/a/b/' /etc/fstab\n"), [])

    def test_unresolved_variable_targets_are_ignored(self):
        self.assertEqual(mt.scan_text('rm "$DIR/x"\n'), [])

    def test_unknown_risk_is_none(self):
        self.assertEqual(mt.risk_floor([]), "none")

    def test_invalid_schema_falls_back_to_echo_title(self):
        result = mt.verify_summary(
            {"title": "Too long " + "x" * 90, "effect": "Does something."},
            ["sudo", "writes:/etc"],
            "Fallback title",
        )
        self.assertEqual(result["summary_source"], "echo-title")
        self.assertEqual(result["fallback_reason"], "invalid-schema")
        self.assertEqual(result["summary"], "Fallback title")
        self.assertTrue(result["validation_errors"])

    def test_contradiction_with_user_config_and_no_changes_claim(self):
        result = mt.verify_summary(
            {"effect": "Makes no changes at all."},
            ["user-config:~/.config/waybar"],
            "Update waybar",
        )
        self.assertEqual(result["fallback_reason"], "contradiction")
        self.assertEqual(result["summary"], "Update waybar")

    def test_extract_title_skips_file_redirect_echo(self):
        text = '#!/bin/bash\necho "KEYMAP=us" > /etc/vconsole.conf\necho "Real title"\n'
        self.assertEqual(mt.extract_title(text), "Real title")


if __name__ == "__main__":
    unittest.main()
