"""Tests for tools/replacement_gates.py. Run with: python3 -m unittest tools/test_replacement_gates.py"""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import replacement_gates as gates  # noqa: E402


class ReplacementGateSummaryTests(unittest.TestCase):
    def test_page_summary_is_generated_from_ledger_and_metrics(self):
        ledger = {
            "release": "1.2.3",
            "commit": "a" * 40,
            "metrics": {
                "cargo_version": "1.2.3",
                "manifest_count": 3,
                "manifest_descriptor_count": 1,
                "bundled_manifest_count": 3,
                "manifest_backends": {"command": 1, "in_process": 1, "remote": 1},
                "fuzz_target_count": 2,
                "omarchy_port_count": 4,
                "omarchy_port_top_level_count": 1,
                "omarchy_port_case_count": 3,
                "test_suite_file_count": 5,
                "rust_test_file_count": 4,
                "python_test_file_count": 1,
            },
            "gates": [
                {
                    "id": 1,
                    "priority": "P0",
                    "requirement": "Unix compatibility",
                    "status": "partial",
                    "evidence_and_gap": "pipes | bytes",
                }
            ],
        }
        page = f"before\n{gates.START}\nold\n{gates.END}\nafter\n"
        result = gates.render(ledger, page)
        self.assertIn("Execute `1.2.3`", result)
        self.assertIn("`" + "a" * 40 + "`", result)
        self.assertIn("| Manifests (`manifests/*.json`) | 3 (+ 1 in `manifests/descriptors/`) |", result)
        self.assertIn("`command`: 1, `in_process`: 1, `remote`: 1", result)
        self.assertIn("| Fuzz targets (`fuzz/fuzz_targets/*.rs`) | 2 |", result)
        self.assertIn("4 (1 top-level, 3 case directories)", result)
        self.assertIn("5 (4 Rust, 1 Python)", result)
        self.assertIn("pipes \\| bytes", result)
        self.assertNotIn("old", result)

    def test_collect_metrics_on_synthetic_repo(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "execute"\nversion = "0.9.9"\n',
                encoding="utf-8",
            )
            manifests = root / "manifests"
            (manifests / "descriptors").mkdir(parents=True)
            (manifests / "a.json").write_text(
                json.dumps({"name": "a", "contract": {"backend": "in_process"}}),
                encoding="utf-8",
            )
            (manifests / "b.json").write_text(
                json.dumps({"name": "b", "contract": {"backend": "command"}}),
                encoding="utf-8",
            )
            (manifests / "c.json").write_text(
                json.dumps({"name": "c", "contract": {"backend": "json_lines_worker"}}),
                encoding="utf-8",
            )
            (manifests / "d.json").write_text(
                json.dumps({"name": "d", "contract": {"backend": "remote"}}),
                encoding="utf-8",
            )
            (manifests / "cd.json").write_text(
                json.dumps({"name": "cd", "builtin": "cd"}),
                encoding="utf-8",
            )
            (manifests / "descriptors" / "d.descriptor.json").write_text(
                "{}", encoding="utf-8"
            )
            bundled = root / "src" / "bundled_manifests"
            bundled.mkdir(parents=True)
            (bundled / "index.rs").write_text(
                "static ENTRIES: [BundledEntry; 5] = [];\n", encoding="utf-8"
            )
            fuzz = root / "fuzz" / "fuzz_targets"
            fuzz.mkdir(parents=True)
            (fuzz / "t1.rs").write_text("", encoding="utf-8")
            (fuzz / "t2.rs").write_text("", encoding="utf-8")
            omarchy = root / "examples" / "omarchy-ports"
            (omarchy / "case1").mkdir(parents=True)
            (omarchy / "top.program").write_text("", encoding="utf-8")
            (omarchy / "case1" / "port.program").write_text("", encoding="utf-8")
            (omarchy / "README.md").write_text("", encoding="utf-8")
            tests = root / "tests"
            tests.mkdir()
            (tests / "a.rs").write_text("", encoding="utf-8")
            (tests / "b.py").write_text("", encoding="utf-8")
            (tests / "notes.proptest-regressions").write_text("", encoding="utf-8")

            metrics = gates.collect_metrics(root)
            self.assertEqual(metrics["cargo_version"], "0.9.9")
            self.assertEqual(metrics["manifest_count"], 5)
            self.assertEqual(metrics["manifest_descriptor_count"], 1)
            self.assertEqual(metrics["bundled_manifest_count"], 5)
            self.assertEqual(
                metrics["manifest_backends"],
                {
                    "builtin": 1,
                    "command": 1,
                    "in_process": 1,
                    "json_lines_worker": 1,
                    "remote": 1,
                },
            )
            self.assertEqual(metrics["fuzz_target_count"], 2)
            self.assertEqual(metrics["omarchy_port_count"], 2)
            self.assertEqual(metrics["omarchy_port_top_level_count"], 1)
            self.assertEqual(metrics["omarchy_port_case_count"], 1)
            self.assertEqual(metrics["test_suite_file_count"], 2)
            self.assertEqual(metrics["rust_test_file_count"], 1)
            self.assertEqual(metrics["python_test_file_count"], 1)

    def test_validate_ledger_detects_drift_and_dishonest_claim(self):
        metrics = {"manifest_count": 10}
        valid = {
            "release": "0.9.0-rc.5",
            "commit": "b" * 40,
            "full_replacement_claim_allowed": False,
            "metrics": metrics,
            "gates": [{"id": 1, "status": "partial"}],
        }
        self.assertEqual(
            gates.validate_ledger(valid, release="0.9.0-rc.5", metrics=metrics),
            [],
        )

        drifted = dict(valid, metrics={"manifest_count": 9})
        self.assertTrue(
            any("metrics are stale" in e for e in gates.validate_ledger(drifted, release="0.9.0-rc.5", metrics=metrics))
        )

        dishonest = dict(valid, full_replacement_claim_allowed=True)
        self.assertTrue(
            any("full_replacement_claim_allowed" in e for e in gates.validate_ledger(dishonest, release="0.9.0-rc.5", metrics=metrics))
        )

        bad_status = dict(valid, gates=[{"id": 1, "status": "almost_done"}])
        self.assertTrue(
            any("invalid status" in e for e in gates.validate_ledger(bad_status, release="0.9.0-rc.5", metrics=metrics))
        )

    def test_committed_json_and_page_are_current_and_consistent(self):
        ledger = json.loads(gates.LEDGER.read_text(encoding="utf-8"))
        page = gates.PAGE.read_text(encoding="utf-8")
        metrics = gates.collect_metrics()
        self.assertEqual(
            gates.validate_ledger(ledger, release=gates.current_release(), metrics=metrics),
            [],
        )
        self.assertEqual(gates.render(ledger, page), page)
        self.assertFalse(ledger["full_replacement_claim_allowed"])


if __name__ == "__main__":
    unittest.main()
