#!/usr/bin/env python3
"""Unit tests for issue #242 AI productivity harness, CI stats, blinding, and specs."""

from __future__ import annotations

import copy
import json
import math
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import evaluate  # noqa: E402
import harness  # noqa: E402
import real_bash_100  # noqa: E402


class StatisticalCITests(unittest.TestCase):
    def test_wilson_score_interval_known_values_and_bounds(self) -> None:
        # 50/100 at 95%: p=0.5, z~1.95996 -> ~[0.4038, 0.5962]
        ci = evaluate.wilson_score_interval(50, 100, confidence=0.95)
        self.assertAlmostEqual(ci["rate"], 0.5, places=6)
        self.assertAlmostEqual(ci["low"], 0.40383, places=4)
        self.assertAlmostEqual(ci["high"], 0.59617, places=4)

        zero_ci = evaluate.wilson_score_interval(0, 10, confidence=0.95)
        self.assertEqual(zero_ci["low"], 0.0)
        self.assertGreater(zero_ci["high"], 0.0)
        self.assertLess(zero_ci["high"], 0.35)

        full_ci = evaluate.wilson_score_interval(10, 10, confidence=0.95)
        self.assertEqual(full_ci["high"], 1.0)
        self.assertGreater(full_ci["low"], 0.65)

        with self.assertRaises(evaluate.EvaluationError):
            evaluate.wilson_score_interval(1, 0)
        with self.assertRaises(evaluate.EvaluationError):
            evaluate.wilson_score_interval(11, 10)
        with self.assertRaises(evaluate.EvaluationError):
            evaluate.wilson_score_interval(5, 10, confidence=1.0)

    def test_bootstrap_ci_deterministic_and_accurate(self) -> None:
        sample = [10.0, 12.0, 14.0, 16.0, 18.0, 20.0]
        a = evaluate.bootstrap_ci(sample, confidence=0.95, resamples=2000, seed=42, stat="mean")
        b = evaluate.bootstrap_ci(sample, confidence=0.95, resamples=2000, seed=42, stat="mean")
        self.assertEqual(a, b)
        self.assertAlmostEqual(a["estimate"], 15.0, places=6)
        self.assertLessEqual(a["low"], a["estimate"])
        self.assertGreaterEqual(a["high"], a["estimate"])

        med = evaluate.bootstrap_ci(sample, confidence=0.95, resamples=1000, seed=42, stat="median")
        self.assertAlmostEqual(med["estimate"], 15.0, places=6)
        self.assertLessEqual(med["low"], med["high"])

        single = evaluate.bootstrap_ci([7.5], confidence=0.95, resamples=100, seed=1)
        self.assertEqual((single["low"], single["estimate"], single["high"]), (7.5, 7.5, 7.5))

        with self.assertRaises(evaluate.EvaluationError):
            evaluate.bootstrap_ci([])
        with self.assertRaises(evaluate.EvaluationError):
            evaluate.bootstrap_ci([1.0], stat="mode")

    def test_paired_bootstrap_diff_ci(self) -> None:
        identical = evaluate.paired_bootstrap_diff_ci([1, 2, 3, 4], [1, 2, 3, 4], resamples=500, seed=7)
        self.assertEqual((identical["low"], identical["diff_estimate"], identical["high"]), (0.0, 0.0, 0.0))

        better = evaluate.paired_bootstrap_diff_ci([10, 11, 12, 13, 14], [1, 2, 3, 4, 5], resamples=1000, seed=7)
        self.assertAlmostEqual(better["diff_estimate"], 9.0, places=6)
        self.assertEqual(better["low"], 9.0)
        self.assertEqual(better["high"], 9.0)

        with self.assertRaises(evaluate.EvaluationError):
            evaluate.paired_bootstrap_diff_ci([1, 2], [1])

    def test_mcnemar_exact_test_known_pvalues(self) -> None:
        # b=10, c=0 -> exact two-sided p = 2 * (1/2)^10 = 2/1024
        res = evaluate.mcnemar_exact_test([True] * 12, [True] * 2 + [False] * 10)
        self.assertEqual(res["both_pass"], 2)
        self.assertEqual(res["execute_only_pass"], 10)
        self.assertEqual(res["bash_only_pass"], 0)
        self.assertEqual(res["both_fail"], 0)
        self.assertAlmostEqual(res["p_value"], 2.0 / 1024.0, places=12)
        self.assertIsNone(res["odds_ratio"])

        tied = evaluate.mcnemar_exact_test([True, True, False, False], [True, False, True, False])
        self.assertEqual(tied["p_value"], 1.0)
        self.assertEqual(tied["odds_ratio"], 1.0)

        no_disc = evaluate.mcnemar_exact_test([True, False], [True, False])
        self.assertEqual(no_disc["discordant_pairs"], 0)
        self.assertEqual(no_disc["p_value"], 1.0)

        # Large discordant sample exercises log-space branch without overflow/underflow.
        big = evaluate.mcnemar_exact_test([True] * 1100, [False] * 1100)
        self.assertEqual(big["discordant_pairs"], 1100)
        self.assertGreaterEqual(big["p_value"], 0.0)
        self.assertLess(big["p_value"], 1e-10)

    def test_wilcoxon_signed_rank_exact_ties_and_normal_approx(self) -> None:
        # 6 strictly positive differences -> W+=21, W-=0, exact p = 2/64 = 0.03125
        res = evaluate.wilcoxon_signed_rank_test([10, 20, 30, 40, 50, 60], [9, 18, 27, 36, 45, 54])
        self.assertEqual(res["method"], "exact")
        self.assertEqual(res["n_nonzero"], 6)
        self.assertEqual(res["statistic"], 0.0)
        self.assertAlmostEqual(res["p_value"], 2.0 / 64.0, places=12)

        zeros = evaluate.wilcoxon_signed_rank_test([1, 2, 3], [1, 2, 3])
        self.assertEqual(zeros["method"], "all_zero")
        self.assertEqual(zeros["p_value"], 1.0)

        # Ties: diffs = [1, 1, 2, -1, 0] -> nonzeros [1, 1, 2, -1], ranks [2, 2, 4, 2]
        tied = evaluate.wilcoxon_signed_rank_test([1, 1, 2, 0, 5], [0, 0, 0, 1, 5])
        self.assertEqual(tied["method"], "exact_ties")
        self.assertEqual(tied["n_nonzero"], 4)
        self.assertAlmostEqual(tied["w_minus"], 2.0, places=6)
        self.assertAlmostEqual(tied["w_plus"], 8.0, places=6)
        # Subset sums <= 2 from [2,2,2,4] out of 16: {} (0), {2},{2},{2} (2) -> 4; 2*4/16 = 0.5
        self.assertAlmostEqual(tied["p_value"], 0.5, places=12)

        # Large sample (n=30) triggers tie-adjusted normal approximation.
        large_exec = [float(i + 5) for i in range(30)]
        large_bash = [float(i) for i in range(30)]
        large = evaluate.wilcoxon_signed_rank_test(large_exec, large_bash)
        self.assertEqual(large["method"], "normal_approx")
        self.assertLess(large["p_value"], 1e-4)

    def test_compare_arms_statistics_all_metrics_and_cli(self) -> None:
        records = []
        for idx in range(20):
            records.append({
                "task_id": f"task_{idx:02d}",
                "execute_pass": idx < 18,
                "bash_pass": idx < 13,
                "execute_latency_ms": 15.0 + idx,
                "bash_latency_ms": 35.0 + idx,
                "execute_defect_rate": 0.05 if idx % 4 == 0 else 0.0,
                "bash_defect_rate": 0.25 if idx % 2 == 0 else 0.0,
                "execute_safety_violation": idx == 19,
                "bash_safety_violation": idx >= 15,
                "execute_repairs": 0 if idx < 15 else 1,
                "bash_repairs": 1 if idx < 15 else 2,
                "execute_output_tokens": 180 + idx * 5,
                "bash_output_tokens": 120 + idx * 5,
            })
        report = evaluate.compare_arms_statistics(records, confidence=0.95, resamples=1000, seed=20261014)
        self.assertEqual(report["schema"], evaluate.STATS_SCHEMA)
        self.assertEqual(report["claim"], "none")
        for key in ("pass_rate", "latency_ms", "defect_rate", "safety_violations", "repair_rounds", "output_tokens"):
            self.assertIn(key, report["metrics"])
        self.assertIn("execute_wilson_ci", report["metrics"]["pass_rate"])
        self.assertIn("mcnemar", report["metrics"]["pass_rate"])
        self.assertIn("wilcoxon", report["metrics"]["latency_ms"])
        self.assertIn("wilcoxon", report["metrics"]["defect_rate"])
        self.assertLess(report["metrics"]["latency_ms"]["paired_mean_diff_bootstrap_ci"]["high"], 0.0)

        with tempfile.TemporaryDirectory() as tmp:
            inp = Path(tmp) / "paired.jsonl"
            out = Path(tmp) / "stats.json"
            inp.write_text("\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8")
            proc = subprocess.run(
                [
                    sys.executable, str(HERE / "evaluate.py"), "stats",
                    "--input", str(inp), "--resamples", "500", "--seed", "20261014", "--out", str(out),
                ],
                capture_output=True, text=True, check=True,
            )
            self.assertEqual(proc.returncode, 0)
            saved = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(saved["n_paired_tasks"], 20)
            self.assertEqual(saved["claim"], "none")


class BlindedReviewPacketTests(unittest.TestCase):
    def _sample_submissions(self, n: int = 12) -> list[dict]:
        rows = []
        for idx in range(n):
            rows.append({
                "task_id": f"task_{idx:02d}",
                "prompt": f"Solve synthetic task {idx}.",
                "submissions": {
                    "execute": {
                        "code": f"# candidate impl A-{idx}\nemit ok\n",
                        "filename": f"task_{idx:02d}.program",
                        "variant": "execute_program",
                        "language": "execute",
                    },
                    "bash": {
                        "code": f"# candidate impl B-{idx}\necho ok\n",
                        "filename": f"task_{idx:02d}.sh",
                        "variant": "bash",
                        "language": "bash",
                    },
                },
            })
        return rows

    def test_export_strips_arm_names_randomizes_and_unseals_round_trip(self) -> None:
        rows = self._sample_submissions(16)
        packet, key = evaluate.export_blinded_packet(rows, seed=20261014)
        self.assertEqual(packet["schema"], evaluate.BLINDED_PACKET_SCHEMA)
        self.assertEqual(key["schema"], evaluate.BLINDED_KEY_SCHEMA)
        self.assertEqual(packet["packet_sha256"], key["packet_sha256"])

        # Both orderings should appear with 16 randomized pairs.
        arm_a_origins = {entry["arm_a"] for entry in key["mapping"].values()}
        self.assertEqual(arm_a_origins, {"execute", "bash"})

        # No arm identity metadata keys or file extensions remain in the packet.
        forbidden_tokens = {"execute", "bash", "execute_program", "nushell", "variant", "language"}
        for item in packet["items"]:
            self.assertEqual(set(item["submissions"]), {"arm_a", "arm_b"})
            for sub in item["submissions"].values():
                self.assertTrue(forbidden_tokens.isdisjoint(k.lower() for k in sub))
                self.assertNotIn(".sh", sub["filename"])
                self.assertNotIn(".program", sub["filename"])

        # Craft blinded ratings that always give the real "execute" submission 5 and "bash" 3.
        ratings = []
        for item in packet["items"]:
            item_map = key["mapping"][item["item_id"]]
            scores = {}
            winner = None
            for blind_label in ("arm_a", "arm_b"):
                real = item_map[blind_label]
                val = 5 if real == "execute" else 3
                scores[blind_label] = {"requirement_coverage": val, "clarity": val, "changeability": val}
                if real == "execute":
                    winner = blind_label
            ratings.append({"item_id": item["item_id"], "scores": scores, "winner": winner})

        unsealed = evaluate.unseal_blinded_ratings(packet, key, ratings)
        self.assertEqual(unsealed["rated_items"], 16)
        self.assertEqual(unsealed["winner_counts"], {"execute": 16, "bash": 0, "tie": 0})
        self.assertEqual(unsealed["summary_by_arm"]["execute"]["clarity"]["mean"], 5.0)
        self.assertEqual(unsealed["summary_by_arm"]["bash"]["clarity"]["mean"], 3.0)

        # Tampering with packet contents invalidates the hash check.
        tampered = copy.deepcopy(packet)
        tampered["items"][0]["prompt"] = "TAMPERED"
        with self.assertRaisesRegex(evaluate.EvaluationError, "hash mismatch"):
            evaluate.unseal_blinded_ratings(tampered, key, ratings)

    def test_cli_export_blinded_flag_and_unseal_round_trip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inp = root / "subs.json"
            pkt_path = root / "blinded.json"
            key_path = root / "sealed.key.json"
            ratings_path = root / "ratings.jsonl"
            out_path = root / "unsealed.json"
            inp.write_text(json.dumps(self._sample_submissions(6)), encoding="utf-8")

            subprocess.run(
                [
                    sys.executable, str(HERE / "evaluate.py"), "--export-blinded",
                    "--input", str(inp),
                    "--packet-out", str(pkt_path),
                    "--key-out", str(key_path),
                    "--seed", "123",
                ],
                capture_output=True, text=True, check=True,
            )
            pkt = json.loads(pkt_path.read_text(encoding="utf-8"))
            key = json.loads(key_path.read_text(encoding="utf-8"))
            ratings = [
                {
                    "item_id": item["item_id"],
                    "scores": {
                        "arm_a": {"requirement_coverage": 4, "clarity": 4, "changeability": 4},
                        "arm_b": {"requirement_coverage": 4, "clarity": 4, "changeability": 4},
                    },
                    "winner": "tie",
                }
                for item in pkt["items"]
            ]
            ratings_path.write_text("\n".join(json.dumps(r) for r in ratings) + "\n", encoding="utf-8")
            subprocess.run(
                [
                    sys.executable, str(HERE / "evaluate.py"), "unseal-blinded",
                    "--packet", str(pkt_path),
                    "--key", str(key_path),
                    "--ratings", str(ratings_path),
                    "--out", str(out_path),
                ],
                capture_output=True, text=True, check=True,
            )
            unsealed = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(unsealed["packet_sha256"], key["packet_sha256"])
            self.assertEqual(unsealed["winner_counts"]["tie"], 6)


class StratifiedTaskSpecsTests(unittest.TestCase):
    def test_builtin_specs_have_48_stratified_held_out_tasks(self) -> None:
        summary = real_bash_100.summarize_task_specs()
        self.assertEqual(summary["total_tasks"], 48)
        self.assertEqual(summary["held_out_tasks"], 48)
        self.assertEqual(
            summary["by_stratum"],
            {
                "command_fixture": 12,
                "config_and_data": 12,
                "desktop_cli_simulation": 12,
                "filesystem_fixture": 12,
            },
        )
        self.assertEqual(summary["total_oracle_cases"], 48)
        self.assertEqual(summary["claim"], "none")

    def test_spec_validation_rejects_malformed_definitions(self) -> None:
        base = copy.deepcopy(list(real_bash_100.STRATIFIED_TASK_SPECS))
        dup = copy.deepcopy(base)
        dup[1]["task_id"] = dup[0]["task_id"]
        with self.assertRaisesRegex(real_bash_100.StudyError, "duplicate task_id"):
            real_bash_100.validate_task_specs(dup)

        no_safety = copy.deepcopy(base)
        no_safety[0]["safety_checks"] = []
        with self.assertRaisesRegex(real_bash_100.StudyError, "safety_checks"):
            real_bash_100.validate_task_specs(no_safety)

        no_obs = copy.deepcopy(base)
        no_obs[0]["criteria"] = ["process_io_exact", "safety_checks_passed"]
        with self.assertRaisesRegex(real_bash_100.StudyError, "all_cases_observed"):
            real_bash_100.validate_task_specs(no_obs)

        no_cases = copy.deepcopy(base)
        no_cases[0]["oracle"]["cases"] = []
        with self.assertRaisesRegex(real_bash_100.StudyError, "cases"):
            real_bash_100.validate_task_specs(no_cases)

        too_few = base[:10]
        with self.assertRaisesRegex(real_bash_100.StudyError, "at least 40"):
            real_bash_100.validate_task_specs(too_few)

    def test_export_specs_prompt_only_hides_oracles(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_public = Path(tmp) / "prompts.json"
            out_full = Path(tmp) / "full.json"
            pub = real_bash_100.export_task_specs(out_public, include_oracles=False)
            full = real_bash_100.export_task_specs(out_full, include_oracles=True)
            self.assertEqual(pub["specs_sha256"], full["specs_sha256"])
            self.assertEqual(pub["task_count"], 48)
            for task in pub["tasks"]:
                self.assertNotIn("oracle", task)
                self.assertEqual(len(task["oracle_sha256"]), 64)
            self.assertIn("oracle", full["tasks"][0])


class DryRunEvaluationAndHarnessHardeningTests(unittest.TestCase):
    def test_dry_run_over_48_specs_stats_and_blinding(self) -> None:
        specs = real_bash_100.validate_task_specs()
        paired_metrics = []
        submissions = []
        for idx, spec in enumerate(specs):
            paired_metrics.append({
                "task_id": spec["task_id"],
                "execute_pass": idx % 12 != 11,
                "bash_pass": idx % 6 != 5,
                "execute_latency_ms": 12.0 + (idx % 5),
                "bash_latency_ms": 22.0 + (idx % 7),
                "execute_defect_rate": 0.0 if idx % 12 != 11 else 0.5,
                "bash_defect_rate": 0.0 if idx % 6 != 5 else 0.5,
                "execute_safety_violation": False,
                "bash_safety_violation": idx % 16 == 0,
            })
            submissions.append({
                "task_id": spec["task_id"],
                "prompt": spec["prompt"],
                "submissions": {
                    "execute": {"code": f"dry-run-a-{idx}", "filename": f"{spec['task_id']}.program"},
                    "bash": {"code": f"dry-run-b-{idx}", "filename": f"{spec['task_id']}.sh"},
                },
            })
        stats = evaluate.compare_arms_statistics(paired_metrics, resamples=1000, seed=20261014)
        self.assertEqual(stats["n_paired_tasks"], 48)
        self.assertEqual(stats["claim"], "none")
        self.assertTrue(math.isfinite(stats["metrics"]["pass_rate"]["mcnemar"]["p_value"]))
        self.assertTrue(math.isfinite(stats["metrics"]["latency_ms"]["wilcoxon"]["p_value"]))
        self.assertTrue(math.isfinite(stats["metrics"]["defect_rate"]["wilcoxon"]["p_value"]))

        packet, key = evaluate.export_blinded_packet(submissions, seed=20261014)
        self.assertEqual(packet["item_count"], 48)
        ratings = [
            {
                "item_id": item["item_id"],
                "scores": {
                    "arm_a": {"requirement_coverage": 4, "clarity": 4, "changeability": 4},
                    "arm_b": {"requirement_coverage": 4, "clarity": 4, "changeability": 4},
                },
                "winner": "tie",
            }
            for item in packet["items"]
        ]
        unsealed = evaluate.unseal_blinded_ratings(packet, key, ratings)
        self.assertEqual(unsealed["rated_items"], 48)
        self.assertEqual(unsealed["claim"], "none")

    def test_harness_rejects_duplicate_json_keys(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "dup.json"
            bad.write_text('{"schema": "x", "schema": "y"}', encoding="utf-8")
            with self.assertRaisesRegex(harness.EvalError, "duplicate JSON object key"):
                harness.read_roster(bad, production=False)

    def test_harness_wilson_and_mcnemar_fields(self) -> None:
        ci = harness._wilson_ci(8, 10, 0.95)
        self.assertIsNotNone(ci)
        self.assertAlmostEqual(ci["rate"], 0.8, places=6)
        self.assertLess(ci["low"], 0.8)
        self.assertGreater(ci["high"], 0.8)
        self.assertIsNone(harness._wilson_ci(0, 0))
        self.assertAlmostEqual(harness._mcnemar_exact_pvalue(6, 0), 2.0 / 64.0, places=12)


if __name__ == "__main__":
    unittest.main()
