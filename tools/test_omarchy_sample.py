"""Tests for tools/omarchy_sample.py. Run with: python tools/test_omarchy_sample.py"""

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import omarchy_sample as sample  # noqa: E402


class ApportionTests(unittest.TestCase):
    def test_split_sums_to_total_and_is_deterministic(self):
        weights = {"a": 1, "b": 1, "c": 1}
        first = sample.apportion(10, weights)
        self.assertEqual(sum(first.values()), 10)
        self.assertEqual(first, sample.apportion(10, weights))

    def test_remainder_ties_go_to_the_first_key(self):
        self.assertEqual(sample.apportion(1, {"x": 1, "y": 1}), {"x": 1, "y": 0})


class BandTests(unittest.TestCase):
    def test_band_boundaries(self):
        self.assertEqual(sample.band_of(49), "under_50")
        self.assertEqual(sample.band_of(50), "50_to_200")
        self.assertEqual(sample.band_of(200), "50_to_200")
        self.assertEqual(sample.band_of(201), "over_200")

    def test_quota_is_capped_at_population_and_shortfall_moves_to_middle(self):
        population = {"under_50": 283, "50_to_200": 127, "over_200": 34}
        quotas = sample.band_quotas(population, 150)
        self.assertEqual(quotas, {"under_50": 60, "50_to_200": 56, "over_200": 34})
        self.assertEqual(sum(quotas.values()), 150)


class SampleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.first = sample.build_sample()
        cls.second = sample.build_sample()

    def test_two_runs_with_the_same_seed_are_identical(self):
        self.assertEqual(sample.render(self.first), sample.render(self.second))

    def test_band_quotas_are_met_exactly(self):
        self.assertEqual(self.first["counts"]["bands"], self.first["quotas"]["bands"])
        self.assertEqual(self.first["quotas"]["bands"], {"under_50": 60, "50_to_200": 56, "over_200": 34})

    def test_sample_has_150_distinct_inventory_commands(self):
        commands = self.first["commands"]
        self.assertEqual(len(commands), sample.SAMPLE_SIZE)
        paths = [c["path"] for c in commands]
        self.assertEqual(len(set(paths)), len(paths))

        inventory, _ = sample.load_inventory(sample.INVENTORY)
        by_path = {entry["path"]: entry for entry in inventory["commands"]}
        for command in commands:
            entry = by_path[command["path"]]
            self.assertEqual(command["lines"], entry["lines"])
            self.assertEqual(command["sha256"], entry["sha256"])
            self.assertEqual(command["band"], sample.band_of(entry["lines"]))
            self.assertEqual(command["family"], sample.family_of(command["path"]))

    def test_family_counts_match_the_commands(self):
        counted = {}
        for command in self.first["commands"]:
            counted[command["family"]] = counted.get(command["family"], 0) + 1
        self.assertEqual(counted, self.first["counts"]["families"])

    def test_every_over_200_line_command_is_in_the_sample(self):
        inventory, _ = sample.load_inventory(sample.INVENTORY)
        big = {e["path"] for e in inventory["commands"] if e["lines"] > 200}
        chosen = {c["path"] for c in self.first["commands"] if c["band"] == "over_200"}
        self.assertEqual(chosen, big)

    def test_committed_sample_matches_regeneration(self):
        with open(sample.OUTPUT, "rb") as handle:
            committed = handle.read()
        self.assertEqual(
            committed,
            sample.render(self.first),
            "examples/omarchy-ports/sample-150.json differs from tools/omarchy_sample.py; regenerate it",
        )

    def test_at_least_30_sampled_commands_exceed_100_lines(self):
        over_100 = [c for c in self.first["commands"] if c["lines"] > 100]
        self.assertGreaterEqual(len(over_100), sample.GATE_OVER_100_MIN)


class CampaignProgressTests(unittest.TestCase):
    def _write_file(self, path: str, content: str) -> None:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(content)

    def _build_fixture(self, root: str):
        sample_path = os.path.join(root, "sample-150.json")
        ports_dir = os.path.join(root, "ports")
        rewrites_dir = os.path.join(root, "rewrites")
        helpers_dir = os.path.join(root, "helpers")
        os.makedirs(ports_dir)
        os.makedirs(rewrites_dir)
        os.makedirs(helpers_dir)

        commands = [
            {"path": "bin/omarchy-alpha-one", "family": "alpha", "band": "under_50", "lines": 20, "sha256": "a1"},
            {"path": "bin/omarchy-alpha-two", "family": "alpha", "band": "50_to_200", "lines": 120, "sha256": "a2"},
            {"path": "bin/omarchy-beta-one", "family": "beta", "band": "over_200", "lines": 250, "sha256": "b1"},
            {"path": "bin/omarchy-beta-two", "family": "beta", "band": "under_50", "lines": 15, "sha256": "b2"},
            {"path": "bin/omarchy-gamma-one", "family": "gamma", "band": "50_to_200", "lines": 80, "sha256": "g1"},
            {"path": "bin/omarchy-delta-one", "family": "delta", "band": "over_200", "lines": 300, "sha256": "d1"},
        ]
        self._write_file(sample_path, json.dumps({
            "schema": 1,
            "issue": 397,
            "seed": 397,
            "sample_size": len(commands),
            "commands": commands,
        }))

        # Ported via ports_dir (directory port with case.json + interface .program file).
        self._write_file(os.path.join(ports_dir, "omarchy-alpha-one", "port.program"), "execute 1\n")
        self._write_file(
            os.path.join(ports_dir, "omarchy-alpha-one", "case.json"),
            json.dumps({"version": 1, "cases": [{"name": "ok"}, {"name": "fail"}]}),
        )
        # Outside the sample; should appear in unmatched_ports.
        self._write_file(os.path.join(ports_dir, "omarchy-outside-cmd.program"), "execute 1\n")

        # Ported via rewrites_dir using bin/ header comment (even with different filename stem)
        # and also covering a command without bin/ prefix.
        self._write_file(
            os.path.join(rewrites_dir, "01-custom-name.program"),
            "# Upstream: omacom/omarchy bin/omarchy-beta-one\nexecute 1\n",
        )
        self._write_file(
            os.path.join(rewrites_dir, "02-no-bin.program"),
            "# Omarchy omarchy-alpha-one, pinned abc\nexecute 1\n",
        )

        # Ported via helpers_dir with primary command and alias.
        self._write_file(os.path.join(helpers_dir, "gamma-helper", "helper.program"), "execute 1\n")
        self._write_file(
            os.path.join(helpers_dir, "gamma-helper", "cases.json"),
            json.dumps({
                "omarchy_command": "omarchy-gamma-one",
                "aliases": ["omarchy-gamma-alias"],
                "cases": [{"name": "c1"}],
            }),
        )
        return sample_path, ports_dir, rewrites_dir, helpers_dir

    def test_cross_references_all_sources_without_double_counting(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = self._build_fixture(tmp)
            progress = sample.campaign_progress(*paths, next_batch=3)

        summary = progress["summary"]
        self.assertEqual(summary["gate_name"], "150-command gate")
        self.assertEqual(summary["gate_target"], 6)
        self.assertEqual(summary["ported_count"], 3)
        self.assertEqual(summary["remaining_count"], 3)
        self.assertEqual(summary["completion_pct"], 50.0)
        self.assertEqual(summary["gate_status"], "not_met")
        self.assertFalse(summary["gate_met"])
        self.assertEqual(summary["lines_total"], 785)
        self.assertEqual(summary["lines_ported"], 350)
        self.assertEqual(summary["lines_remaining"], 435)
        self.assertEqual(summary["over_100_total"], 3)
        self.assertEqual(summary["over_100_ported"], 1)
        self.assertEqual(summary["over_100_remaining"], 2)

        by_name = {row["name"]: row for row in progress["commands"]}
        # omarchy-alpha-one is in both ports and rewrites, counted once in summary.
        self.assertEqual(by_name["omarchy-alpha-one"]["sources"], ["ports", "rewrites"])
        self.assertTrue(by_name["omarchy-alpha-one"]["has_case"])
        self.assertEqual(by_name["omarchy-alpha-one"]["case_count"], 2)
        self.assertEqual(by_name["omarchy-beta-one"]["sources"], ["rewrites"])
        self.assertEqual(by_name["omarchy-gamma-one"]["sources"], ["helpers"])
        self.assertEqual(by_name["omarchy-gamma-one"]["case_count"], 1)
        self.assertFalse(by_name["omarchy-delta-one"]["ported"])

        self.assertEqual(progress["unmatched_ports"], ["omarchy-gamma-alias", "omarchy-outside-cmd"])
        self.assertEqual(progress["sources"]["ports"], {"discovered_commands": 2, "in_sample_commands": 1})
        self.assertEqual(progress["sources"]["rewrites"], {"discovered_commands": 2, "in_sample_commands": 2})
        self.assertEqual(progress["sources"]["helpers"], {"discovered_commands": 2, "in_sample_commands": 1})

    def test_per_band_and_per_family_breakdown(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = self._build_fixture(tmp)
            progress = sample.campaign_progress(*paths, next_batch=2)

        self.assertEqual(progress["bands"]["under_50"]["ported"], 1)
        self.assertEqual(progress["bands"]["under_50"]["total"], 2)
        self.assertEqual(progress["bands"]["under_50"]["remaining"], 1)
        self.assertEqual(progress["bands"]["50_to_200"]["ported"], 1)
        self.assertEqual(progress["bands"]["50_to_200"]["total"], 2)
        self.assertEqual(progress["bands"]["over_200"]["ported"], 1)
        self.assertEqual(progress["bands"]["over_200"]["total"], 2)

        self.assertEqual(list(progress["families"]), ["alpha", "beta", "delta", "gamma"])
        self.assertEqual(progress["families"]["alpha"]["ported_commands"], ["omarchy-alpha-one"])
        self.assertEqual(progress["families"]["alpha"]["remaining_commands"], ["omarchy-alpha-two"])
        self.assertEqual(progress["families"]["delta"]["completion_pct"], 0.0)
        self.assertEqual(progress["families"]["gamma"]["completion_pct"], 100.0)

    def test_next_batch_is_stratified_and_prioritizes_under_represented_families(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = self._build_fixture(tmp)
            batch_3 = sample.campaign_progress(*paths, next_batch=3)["next_batch"]
            batch_0 = sample.campaign_progress(*paths, next_batch=0)["next_batch"]
            batch_all = sample.campaign_progress(*paths, next_batch=50)["next_batch"]

        # delta is 0/1 (0%), alpha is 1/2 (50%, 120 lines), beta is 1/2 (50%, 15 lines).
        self.assertEqual(
            [item["name"] for item in batch_3],
            ["omarchy-delta-one", "omarchy-alpha-two", "omarchy-beta-two"],
        )
        self.assertEqual([item["rank"] for item in batch_3], [1, 2, 3])
        self.assertEqual(batch_0, [])
        self.assertEqual(len(batch_all), 3)

    def test_gate_met_when_all_sampled_commands_are_ported(self):
        with tempfile.TemporaryDirectory() as tmp:
            sample_path, ports_dir, rewrites_dir, helpers_dir = self._build_fixture(tmp)
            for cmd in ("omarchy-alpha-two", "omarchy-beta-two", "omarchy-delta-one"):
                self._write_file(os.path.join(ports_dir, f"{cmd}.program"), "execute 1\n")
            progress = sample.campaign_progress(sample_path, ports_dir, rewrites_dir, helpers_dir)

        self.assertTrue(progress["summary"]["gate_met"])
        self.assertEqual(progress["summary"]["gate_status"], "met")
        self.assertEqual(progress["summary"]["remaining_count"], 0)
        self.assertEqual(progress["summary"]["completion_pct"], 100.0)
        self.assertEqual(progress["next_batch"], [])

    def test_render_determinism_and_repo_cli(self):
        first = sample.campaign_progress()
        second = sample.campaign_progress()
        self.assertEqual(sample.render_progress_json(first), sample.render_progress_json(second))
        self.assertEqual(sample.render_progress_markdown(first), sample.render_progress_markdown(second))

        self.assertEqual(first["sample"]["sample_size"], sample.SAMPLE_SIZE)
        self.assertEqual(
            first["summary"]["ported_count"] + first["summary"]["remaining_count"],
            sample.SAMPLE_SIZE,
        )
        self.assertEqual(
            sum(info["total"] for info in first["families"].values()),
            sample.SAMPLE_SIZE,
        )
        self.assertEqual(
            sum(info["ported"] for info in first["families"].values()),
            first["summary"]["ported_count"],
        )
        self.assertEqual(
            sum(info["total"] for info in first["bands"].values()),
            sample.SAMPLE_SIZE,
        )
        self.assertEqual(
            sum(info["ported"] for info in first["bands"].values()),
            first["summary"]["ported_count"],
        )
        # Default wave of 25 picks 25 distinct families while >= 25 families remain unported.
        unported_families = sum(1 for info in first["families"].values() if info["remaining"] > 0)
        self.assertEqual(len(first["next_batch"]), min(25, first["summary"]["remaining_count"]))
        self.assertEqual(len({item["family"] for item in first["next_batch"]}), min(25, unported_families))

        out_json = io.StringIO()
        with redirect_stdout(out_json):
            rc = sample.main(["--progress", "--json", "--next-batch", "10"])
        self.assertEqual(rc, 0)
        parsed = json.loads(out_json.getvalue())
        self.assertEqual(parsed["summary"], first["summary"])
        self.assertEqual(len(parsed["next_batch"]), 10)

        out_md = io.StringIO()
        with redirect_stdout(out_md):
            rc = sample.main(["--progress", "--markdown", "--next-batch", "5"])
        self.assertEqual(rc, 0)
        md_text = out_md.getvalue()
        self.assertIn("150-command gate", md_text)
        self.assertIn("## Families", md_text)
        self.assertIn("## Next prioritized batch (5 of 5 requested)", md_text)

        # Reject invalid CLI flag combinations.
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                sample.main(["--json"])
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                sample.main(["--progress", "--json", "--markdown"])


if __name__ == "__main__":
    unittest.main()
