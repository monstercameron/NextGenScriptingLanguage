"""Tests for tools/token_cost.py. Run with: python tools/test_token_cost.py"""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import token_cost as tc  # noqa: E402


def write_pair(root: Path, name: str, original: str, port: str) -> None:
    folder = root / name
    folder.mkdir(parents=True)
    (folder / "original.sh").write_text(original, encoding="utf-8", newline="\n")
    (folder / "port.program").write_text(port, encoding="utf-8", newline="\n")


class ArithmeticTests(unittest.TestCase):
    def test_strip_drops_comments_and_blank_lines(self):
        text = "#!/bin/bash\n\n# note\n  # indented note\nq w\n"
        self.assertEqual(tc.strip_text(text), "q w\n")

    def test_measure_counts_words_and_punctuation(self):
        # "x ( y ) ;\n": words x, y; punctuation (, ), ;  -> 5 tokens; 10 bytes
        self.assertEqual(tc.measure("x ( y ) ;\n"), (10, 5))

    def test_fixture_ratios_and_median(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # token ratio 4/2 = 2.0, byte ratio 8/4 = 2.0
            write_pair(root, "a-two", "a b\n", "a b c d\n")
            # token ratio 5/1 = 5.0, byte ratio 10/2 = 5.0
            write_pair(root, "b-five", "x\n", "x ( y ) ;\n")
            # comments and blanks removed: 2 tokens/4 bytes vs 3 tokens/6 bytes
            write_pair(
                root,
                "c-comments",
                "#!/bin/bash\n\n# note\nq w\n",
                "# port note\n\nq w e\n",
            )
            rows = tc.report(root)
            self.assertEqual([r["name"] for r in rows], ["a-two", "b-five", "c-comments"])
            self.assertEqual(rows[0]["token_ratio"], 2.0)
            self.assertEqual(rows[1]["token_ratio"], 5.0)
            self.assertEqual(rows[2]["token_ratio"], 1.5)
            self.assertEqual(rows[2]["byte_ratio"], 1.5)

            summary = tc.summarize(rows)
            self.assertEqual(summary["scripts"], 3)
            self.assertEqual(summary["median_token_ratio"], 2.0)
            self.assertEqual(summary["median_byte_ratio"], 2.0)
            # port tokens 4+5+3 = 12 over original tokens 2+1+2 = 5
            self.assertEqual(summary["aggregate_token_ratio"], 2.4)

    def test_folder_without_port_is_skipped(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_pair(root, "a-pair", "a\n", "a\n")
            (root / "b-missing-port").mkdir()
            (root / "b-missing-port" / "original.sh").write_text("b\n", encoding="utf-8")
            self.assertEqual([r["name"] for r in tc.report(root)], ["a-pair"])


class ByteRuleConsistencyTests(unittest.TestCase):
    def test_inline_comment_stripping_handles_quotes_and_escapes(self):
        bash = (
            "#!/bin/bash\n"
            "\n"
            "# full-line header\n"
            'echo "# keep inside double" # trailing note\n'
            "echo '# keep inside single' # trailing note 2\n"
            'echo \\"#escaped\\" # drop after escaped quotes\n'
            "foo#bar # drop only spaced comment\n"
        )
        expected = (
            'echo "# keep inside double"\n'
            "echo '# keep inside single'\n"
            'echo \\"#escaped\\"\n'
            "foo#bar\n"
        )
        self.assertEqual(tc.strip_inline_comments(bash), expected)

    def test_raw_vs_stripped_vs_code_bytes_are_explicit_and_consistent(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            orig = "#!/bin/bash\n# license line\n\necho hi # inline\n"
            port = (
                "#!/usr/bin/env -S execute --\n"
                "# port comment\n"
                "execute 1\n"
                'run "echo" with arguments ["hi"] # execute-allow: lint.unused_input keep\n'
            )
            write_pair(root, "p-rules", orig, port)
            row = tc.report(root)[0]

            # Raw includes everything
            self.assertEqual(row["original_raw_bytes"], len(orig.encode("utf-8")))
            self.assertEqual(row["port_raw_bytes"], len(port.encode("utf-8")))
            self.assertGreater(row["original_raw_bytes"], row["original_bytes"])
            self.assertGreater(row["port_raw_bytes"], row["port_bytes"])

            # Full-line stripped drops blank lines and full-line '#' comments, keeps inline '#'
            self.assertEqual(row["original_bytes"], len("echo hi # inline\n".encode("utf-8")))
            self.assertEqual(
                row["port_bytes"],
                len(
                    (
                        "execute 1\n"
                        'run "echo" with arguments ["hi"] # execute-allow: lint.unused_input keep\n'
                    ).encode("utf-8")
                ),
            )

            # Code (inline-stripped) drops inline '#' comments for both Bash and Execute
            self.assertEqual(row["original_code_bytes"], len("echo hi\n".encode("utf-8")))
            self.assertEqual(
                row["port_code_bytes"],
                len('execute 1\nrun "echo" with arguments ["hi"]\n'.encode("utf-8")),
            )
            self.assertEqual(
                row["raw_byte_ratio"],
                row["port_raw_bytes"] / row["original_raw_bytes"],
            )
            self.assertEqual(
                row["byte_ratio"],
                row["port_bytes"] / row["original_bytes"],
            )
            self.assertEqual(
                row["code_byte_ratio"],
                row["port_code_bytes"] / row["original_code_bytes"],
            )

            summary = tc.summarize([row])
            self.assertEqual(summary["median_raw_byte_ratio"], row["raw_byte_ratio"])
            self.assertEqual(summary["median_byte_ratio"], row["byte_ratio"])
            self.assertEqual(summary["median_code_byte_ratio"], row["code_byte_ratio"])

    def test_real_corpus_strip_rule_metadata_and_ratios(self):
        rows = tc.report(tc.DEFAULT_ROOT)
        summary = tc.summarize(rows)
        self.assertEqual(tc.STRIP_RULE["comment_delimiter"], "#")
        self.assertEqual(set(tc.STRIP_RULE["languages"]), {"bash", "execute"})
        # Raw ratio is much smaller than stripped ratio because originals have longer headers
        self.assertLess(summary["median_raw_byte_ratio"], summary["median_byte_ratio"])
        # Inline-stripped aggregate bytes exclude `# execute-allow:` directives
        self.assertLess(summary["aggregate_code_byte_ratio"], summary["aggregate_byte_ratio"])
        self.assertLess(summary["aggregate_code_token_ratio"], summary["aggregate_token_ratio"])


class ContributorsTests(unittest.TestCase):
    def test_top_contributors_detects_key_constructs_and_sorts_by_tokens(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            port = (
                "execute 1\n"
                "accept arguments as list of text from arguments "
                "# execute-allow: lint.unused_input compat\n"
                'accept home_dir as text from public environment "HOME" with default ""\n'
                'run "omarchy-cmd" with arguments ["a", "b"] as out and keep status as st\n'
                "run text.trim_final_lf with text out as clean\n"
                'run text.concat with parts [home_dir, "/x"] as path\n'
                "use value clean\n"
                "exit with status st\n"
            )
            write_pair(root, "p-one", "echo hi\n", port)
            items = {c["name"]: c for c in tc.analyze_contributors(root)}
            ordered = tc.analyze_contributors(root)

            # Sorted descending by tokens
            self.assertEqual(
                [c["tokens"] for c in ordered],
                sorted((c["tokens"] for c in ordered), reverse=True),
            )
            self.assertEqual(items["header_execute_1"]["count"], 1)
            self.assertEqual(items["inline_execute_allow"]["count"], 1)
            self.assertEqual(items["inline_execute_allow"]["source"], "stripped")
            self.assertEqual(items["run_with_arguments"]["count"], 1)
            self.assertEqual(items["and_keep_status"]["count"], 1)
            self.assertEqual(items["with_and_clause"]["count"], 1)
            self.assertEqual(items["text_trim_final_lf"]["count"], 1)
            self.assertEqual(items["text_concat"]["count"], 1)
            self.assertEqual(items["use_value"]["count"], 1)
            self.assertEqual(items["accept_arguments_list"]["count"], 1)
            self.assertEqual(items["accept_env"]["count"], 1)
            self.assertEqual(items["exit_with_status"]["count"], 1)
            self.assertEqual(items["use_bytes"]["count"], 0)
            self.assertGreater(items["run_with_arguments"]["share_of_port_tokens"], 0.0)
            self.assertLessEqual(items["run_with_arguments"]["share_of_port_tokens"], 1.0)

    def test_real_corpus_contributors_non_empty(self):
        ordered = tc.analyze_contributors(tc.DEFAULT_ROOT)
        by_name = {c["name"]: c for c in ordered}
        self.assertGreater(by_name["with_and_clause"]["count"], 0)
        self.assertGreater(by_name["run_with_arguments"]["count"], 0)
        self.assertGreater(by_name["and_keep_status"]["count"], 0)
        self.assertGreater(by_name["inline_execute_allow"]["count"], 0)
        self.assertGreater(by_name["text_trim_final_lf"]["count"], 0)
        self.assertEqual(by_name["header_execute_1"]["count"], 20)
        self.assertEqual(by_name["header_execute_1"]["files"], 20)


class OutputTests(unittest.TestCase):
    def run_main(self, argv: list[str]) -> tuple[int, str, str]:
        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = tc.main(argv)
        return code, out.getvalue(), err.getvalue()

    def test_same_fixed_inputs_give_identical_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "pairs"
            write_pair(root, "p-one", "a b\n", "a b c\n")
            write_pair(root, "p-two", "# c\nx\n", "x ( y )\n")
            first = self.run_main(["--root", str(root), "--json", str(Path(tmp) / "one.json")])
            second = self.run_main(["--root", str(root), "--json", str(Path(tmp) / "two.json")])
            self.assertEqual(first, second)
            self.assertEqual(
                (Path(tmp) / "one.json").read_bytes(),
                (Path(tmp) / "two.json").read_bytes(),
            )

    def test_real_ports_report_one_row_each_and_are_deterministic(self):
        self.assertEqual(self.run_main(["--root", str(tc.DEFAULT_ROOT)])[0], 0)
        rows = tc.report(tc.DEFAULT_ROOT)
        self.assertEqual(len(rows), 20)
        self.assertEqual(tc.report(tc.DEFAULT_ROOT), rows)
        self.assertEqual(
            self.run_main(["--root", str(tc.DEFAULT_ROOT)]),
            self.run_main(["--root", str(tc.DEFAULT_ROOT)]),
        )

    def test_json_summary_has_median_token_ratio(self):
        with tempfile.TemporaryDirectory() as tmp:
            out_path = Path(tmp) / "report.json"
            self.assertEqual(self.run_main(["--json", str(out_path)])[0], 0)
            payload = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(payload["summary"]["scripts"], 20)
            self.assertIn("median_token_ratio", payload["summary"])
            self.assertIn("median_byte_ratio", payload["summary"])
            self.assertIn("median_raw_byte_ratio", payload["summary"])
            self.assertIn("median_code_byte_ratio", payload["summary"])
            self.assertIn("strip_rule", payload)
            self.assertIn("top_contributors", payload)
            self.assertGreater(len(payload["top_contributors"]), 0)


class RatchetTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.baseline = Path(self.tmp.name) / "baseline.json"
        self.baseline.write_text(json.dumps({"median_token_ratio": 2.0}), encoding="utf-8")

    def tearDown(self):
        self.tmp.cleanup()

    def summary(self, median: float) -> dict:
        return {"median_token_ratio": median}

    def test_growth_past_slack_fails(self):
        self.assertIsNotNone(tc.check_baseline(self.summary(2.5), self.baseline))

    def test_equal_or_smaller_median_passes(self):
        self.assertIsNone(tc.check_baseline(self.summary(2.0), self.baseline))
        self.assertIsNone(tc.check_baseline(self.summary(1.9), self.baseline))

    def test_growth_within_slack_passes(self):
        self.assertIsNone(tc.check_baseline(self.summary(2.004), self.baseline))

    def test_tolerance_boundary_exact_and_just_over(self):
        # 2.0 + 0.005 == 2.005 in IEEE 754 float -> exact boundary passes
        self.assertIsNone(tc.check_baseline(self.summary(2.005), self.baseline, tolerance=0.005))
        self.assertIsNotNone(
            tc.check_baseline(self.summary(2.0051), self.baseline, tolerance=0.005)
        )
        # Tolerance 0 rejects any growth
        self.assertIsNone(tc.check_baseline(self.summary(2.0), self.baseline, tolerance=0.0))
        self.assertIsNotNone(
            tc.check_baseline(self.summary(2.0001), self.baseline, tolerance=0.0)
        )
        # Custom wider tolerance
        self.assertIsNone(tc.check_baseline(self.summary(2.04), self.baseline, tolerance=0.05))
        self.assertIsNotNone(tc.check_baseline(self.summary(2.06), self.baseline, tolerance=0.05))

    def test_byte_ratio_regression_refused(self):
        both_baseline = Path(self.tmp.name) / "both.json"
        both_baseline.write_text(
            json.dumps({"median_token_ratio": 2.0, "median_byte_ratio": 3.0}),
            encoding="utf-8",
        )
        # Byte regression only
        msg = tc.check_baseline(
            {"median_token_ratio": 2.0, "median_byte_ratio": 3.05},
            both_baseline,
            tolerance=0.01,
        )
        self.assertIsNotNone(msg)
        self.assertIn("median byte ratio", msg)
        self.assertNotIn("median token ratio", msg)

        # Both regress
        msg_both = tc.check_baseline(
            {"median_token_ratio": 2.2, "median_byte_ratio": 3.2},
            both_baseline,
            tolerance=0.01,
        )
        self.assertIsNotNone(msg_both)
        self.assertIn("median token ratio", msg_both)
        self.assertIn("median byte ratio", msg_both)

        # Both pass within tolerance
        self.assertIsNone(
            tc.check_baseline(
                {"median_token_ratio": 2.01, "median_byte_ratio": 3.01},
                both_baseline,
                tolerance=0.01,
            )
        )

    def test_write_baseline_round_trips_with_zero_tolerance(self):
        root = Path(self.tmp.name) / "pairs"
        write_pair(root, "p-one", "a b\n", "a b c\n")
        write_pair(root, "p-two", "x\n", "x y z\n")
        baseline_out = Path(self.tmp.name) / "nested" / "baseline.json"
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            write_code = tc.main(
                ["--root", str(root), "--write-baseline", str(baseline_out)]
            )
            check_code = tc.main(
                [
                    "--root",
                    str(root),
                    "--baseline",
                    str(baseline_out),
                    "--tolerance",
                    "0",
                ]
            )
        self.assertEqual(write_code, 0)
        self.assertEqual(check_code, 0)
        data = json.loads(baseline_out.read_text(encoding="utf-8"))
        self.assertIn("median_token_ratio", data)
        self.assertIn("median_byte_ratio", data)
        self.assertIn("strip_rule", data)

    def test_cli_regression_and_max_median_token_ratio_and_errors(self):
        root = Path(self.tmp.name) / "pairs"
        # token ratio 3/1 = 3.0, byte ratio 6/2 = 3.0
        write_pair(root, "p-one", "a\n", "a b c\n")
        tight = Path(self.tmp.name) / "tight.json"
        tight.write_text(
            json.dumps({"median_token_ratio": 2.5, "median_byte_ratio": 2.5}),
            encoding="utf-8",
        )
        err = io.StringIO()
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err):
            code = tc.main(["--root", str(root), "--baseline", str(tight)])
        self.assertEqual(code, 1)
        self.assertIn("RATCHET FAILED", err.getvalue())

        # --max-median-token-ratio ceiling pass and fail
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(
                tc.main(["--root", str(root), "--max-median-token-ratio", "3.0"]), 0
            )
            self.assertEqual(
                tc.main(["--root", str(root), "--max-median-token-ratio", "2.99"]), 1
            )

        # Invalid tolerance and missing baseline return exit 2
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(
                tc.main(["--root", str(root), "--tolerance", "-0.1"]), 2
            )
            self.assertEqual(
                tc.main(["--root", str(root), "--tolerance", "nan"]), 2
            )
            self.assertEqual(
                tc.main(["--root", str(root), "--max-median-token-ratio", "-1"]), 2
            )
            self.assertEqual(
                tc.main(
                    ["--root", str(root), "--baseline", str(Path(self.tmp.name) / "absent.json")]
                ),
                2,
            )

    def test_committed_baseline_passes(self):
        baseline_path = tc.ROOT / "tools" / "token_cost_baseline.json"
        self.assertTrue(baseline_path.is_file(), f"missing {baseline_path}")
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            code = tc.main(["--baseline", str(baseline_path)])
        self.assertEqual(code, 0)


if __name__ == "__main__":
    unittest.main()
