#!/usr/bin/env python3
"""Measure the Bash baselines of AI gauntlet workflows on their held-out sets.

Discovers every examples/ai-gauntlet/<workflow>/baseline.sh, runs it once per
item in <workflow>/heldout.json (the input is piped on stdin), and scores the
labels it prints. No LLM and no Execute binary are involved. Skips cleanly when
bash cannot be run.

Run directly to print the results table:
    python3 tools/test_ai_gauntlet_baseline.py
"""
from __future__ import annotations

import json
import shutil
import subprocess
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
PROJECT = HERE.parent
GAUNTLET_DIR = PROJECT / "examples" / "ai-gauntlet"
WORKFLOW = "001-log-errors"
WORKFLOW_DIR = GAUNTLET_DIR / WORKFLOW
ABSTAIN = "abstain"

# Measured with the baselines at this commit. Update only when a baseline.sh or
# heldout.json changes on purpose. Each tuple is (correct, abstain, wrong).
EXPECTED_CORRECT = 6
EXPECTED_ABSTAIN = 4
EXPECTED_RESULTS: dict[str, tuple[int, int, int]] = {
    "001-log-errors": (6, 4, 0),
    "002-receipt-json": (6, 4, 0),
    "003-wifi-pick": (6, 3, 1),
    "004-audio-pick": (6, 3, 1),
    "005-config-risk": (6, 3, 1),
    "006-commit-message": (7, 3, 0),
    "007-stderr-explain": (7, 3, 0),
    "008-bug-duplicates": (5, 3, 2),
    "009-todo-urgency": (7, 3, 0),
    "010-download-tag": (6, 4, 0),
    "011-manual-search": (6, 4, 0),
    "012-command-danger": (7, 2, 1),
}
MIN_BASELINED_WORKFLOWS = 10


def find_bash() -> str | None:
    """Return the bash that shutil.which resolves, or None when it does not run.

    A bare "bash" can resolve to the WSL launcher in System32 on Windows, so the
    resolved path is used for every call.
    """
    path = shutil.which("bash")
    if path is None:
        return None
    try:
        probe = subprocess.run([path, "-c", "exit 0"], capture_output=True, timeout=30, check=False)
    except (OSError, subprocess.SubprocessError):
        return None
    return path if probe.returncode == 0 else None


BASH = find_bash()


def discover_workflows() -> list[Path]:
    """Return sorted workflow directories under examples/ai-gauntlet that have baseline.sh."""
    return sorted(
        path.parent
        for path in GAUNTLET_DIR.glob("*/baseline.sh")
        if path.is_file()
    )


def fixture_dir_for(workflow_dir: Path) -> Path:
    prefix = workflow_dir.name.split("-", 1)[0]
    return GAUNTLET_DIR / "fixtures" / prefix


def run_baseline(script_text: str, line: str) -> str:
    """Feed one line to the baseline and return the single label it prints."""
    result = subprocess.run(
        [BASH, "-c", script_text, "baseline.sh"],
        input=line.encode("utf-8"),
        capture_output=True,
        timeout=30,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(f"baseline failed ({result.returncode}): {result.stderr.decode('utf-8', 'replace')}")
    return result.stdout.decode("utf-8").strip()


def score(script_text: str, items: list[dict]) -> dict:
    counts = {"items": len(items), "correct": 0, "abstain": 0, "wrong": 0}
    rows = []
    for item in items:
        observed = run_baseline(script_text, item["input"])
        if observed == ABSTAIN:
            counts["abstain"] += 1
        elif observed == item["expected"]:
            counts["correct"] += 1
        else:
            counts["wrong"] += 1
        rows.append((item["id"], item["expected"], observed))
    counts["rows"] = rows
    return counts


def results_table(counts: dict, workflow: str = WORKFLOW) -> str:
    total = counts["items"]
    lines = [
        "| Workflow | Arm | Items | Accuracy | Abstention | Wrong action |",
        "| --- | --- | --- | --- | --- | --- |",
        f"| {workflow} | Bash baseline | {total} | "
        f"{counts['correct'] / total:.0%} | {counts['abstain'] / total:.0%} | {counts['wrong'] / total:.0%} |",
    ]
    return "\n".join(lines)


def summary_table(all_counts: dict[str, dict]) -> str:
    lines = [
        "| Workflow | Arm | Items | Correct | Abstain | Wrong | Accuracy | Abstention | Wrong action |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    total_items = 0
    total_correct = 0
    total_abstain = 0
    total_wrong = 0
    for workflow, counts in all_counts.items():
        n = counts["items"]
        c = counts["correct"]
        a = counts["abstain"]
        w = counts["wrong"]
        total_items += n
        total_correct += c
        total_abstain += a
        total_wrong += w
        lines.append(
            f"| {workflow} | Bash baseline | {n} | {c} | {a} | {w} | "
            f"{c / n:.0%} | {a / n:.0%} | {w / n:.0%} |"
        )
    if total_items:
        lines.append(
            f"| **Total ({len(all_counts)} workflows)** | Bash baseline | {total_items} | "
            f"{total_correct} | {total_abstain} | {total_wrong} | "
            f"{total_correct / total_items:.1%} | {total_abstain / total_items:.1%} | "
            f"{total_wrong / total_items:.1%} |"
        )
    return "\n".join(lines)


@unittest.skipUnless(BASH is not None, "bash is not available on this machine")
class GauntletBaselineTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.script_text = (WORKFLOW_DIR / "baseline.sh").read_text(encoding="utf-8")
        cls.heldout = json.loads((WORKFLOW_DIR / "heldout.json").read_text(encoding="utf-8"))
        cls.items = cls.heldout["items"]
        cls.counts = score(cls.script_text, cls.items)

    def test_every_item_gets_a_known_label_or_abstains(self):
        allowed = set(self.heldout["labels"]) | {ABSTAIN}
        for item_id, _expected, observed in self.counts["rows"]:
            self.assertIn(observed, allowed, item_id)

    def test_held_out_set_has_ten_items_with_expected_labels(self):
        self.assertEqual(len(self.items), 10)
        for item in self.items:
            self.assertIn(item["expected"], self.heldout["labels"], item["id"])

    def test_held_out_inputs_do_not_appear_in_fixtures(self):
        fixture_text = "\n".join(
            path.read_text(encoding="utf-8", errors="replace")
            for path in (WORKFLOW_DIR.parent / "fixtures" / "001").rglob("*")
            if path.is_file()
        )
        for item in self.items:
            self.assertNotIn(item["input"], fixture_text, item["id"])

    def test_baseline_never_answers_wrongly(self):
        # Abstaining is allowed; a confident wrong label is the failure this measures.
        self.assertEqual(self.counts["wrong"], 0, self.counts["rows"])

    def test_recorded_accuracy_and_abstention_match_measurement(self):
        self.assertEqual(self.counts["correct"], EXPECTED_CORRECT, self.counts["rows"])
        self.assertEqual(self.counts["abstain"], EXPECTED_ABSTAIN, self.counts["rows"])


@unittest.skipUnless(BASH is not None, "bash is not available on this machine")
class AllGauntletBaselinesTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow_dirs = discover_workflows()
        cls.heldouts: dict[str, dict] = {}
        cls.counts_by_workflow: dict[str, dict] = {}
        for wf_dir in cls.workflow_dirs:
            name = wf_dir.name
            script = (wf_dir / "baseline.sh").read_text(encoding="utf-8")
            heldout = json.loads((wf_dir / "heldout.json").read_text(encoding="utf-8"))
            cls.heldouts[name] = heldout
            cls.counts_by_workflow[name] = score(script, heldout["items"])

    def test_discovers_at_least_ten_workflows_with_heldout_sets(self):
        self.assertGreaterEqual(len(self.workflow_dirs), MIN_BASELINED_WORKFLOWS)
        for wf_dir in self.workflow_dirs:
            self.assertTrue((wf_dir / "heldout.json").is_file(), wf_dir.name)
            self.assertTrue((GAUNTLET_DIR / f"{wf_dir.name}.program").is_file(), wf_dir.name)

    def test_heldout_schemas_and_fixture_separation(self):
        for wf_dir in self.workflow_dirs:
            name = wf_dir.name
            heldout = self.heldouts[name]
            with self.subTest(workflow=name):
                self.assertEqual(heldout["version"], 1)
                self.assertEqual(heldout["workflow"], name)
                labels = heldout["labels"]
                self.assertIsInstance(labels, list)
                self.assertGreaterEqual(len(labels), 2)
                items = heldout["items"]
                self.assertGreaterEqual(len(items), 10)
                self.assertLessEqual(len(items), 20)
                ids = [item["id"] for item in items]
                self.assertEqual(len(ids), len(set(ids)), "duplicate item ids")
                fixture_root = fixture_dir_for(wf_dir)
                fixture_text = "\n".join(
                    path.read_text(encoding="utf-8", errors="replace")
                    for path in fixture_root.rglob("*")
                    if path.is_file()
                )
                for item in items:
                    self.assertIn(item["expected"], labels, item["id"])
                    self.assertNotIn(item["input"], fixture_text, item["id"])

    def test_every_baseline_emits_known_label_or_abstain(self):
        for wf_dir in self.workflow_dirs:
            name = wf_dir.name
            allowed = set(self.heldouts[name]["labels"]) | {ABSTAIN}
            with self.subTest(workflow=name):
                for item_id, _expected, observed in self.counts_by_workflow[name]["rows"]:
                    self.assertIn(observed, allowed, item_id)

    def test_recorded_results_match_measurements(self):
        self.assertEqual(
            set(self.counts_by_workflow.keys()),
            set(EXPECTED_RESULTS.keys()),
            "Update EXPECTED_RESULTS when adding or removing a baseline workflow.",
        )
        for name, expected in EXPECTED_RESULTS.items():
            counts = self.counts_by_workflow[name]
            observed = (counts["correct"], counts["abstain"], counts["wrong"])
            with self.subTest(workflow=name):
                self.assertEqual(observed, expected, counts["rows"])


if __name__ == "__main__":
    if BASH is None:
        print("bash is not available; nothing measured")
        sys.exit(0)
    all_counts: dict[str, dict] = {}
    for wf_dir in discover_workflows():
        script = (wf_dir / "baseline.sh").read_text(encoding="utf-8")
        heldout = json.loads((wf_dir / "heldout.json").read_text(encoding="utf-8"))
        measured = score(script, heldout["items"])
        all_counts[wf_dir.name] = measured
        for item_id, expected, observed in measured["rows"]:
            if observed != expected:
                print(f"{wf_dir.name} {item_id}: expected={expected} observed={observed}")
    print(summary_table(all_counts))
