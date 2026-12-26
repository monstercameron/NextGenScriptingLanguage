"""Tests for tools/repair_bench.py. Run with: python tools/test_repair_bench.py

The scoring and mutation tests use fixed text and fake diagnostics, so they need no
execute binary. The end-to-end test runs only when EXECUTE_BIN names a built binary.
"""

from __future__ import annotations

import io
import json
import os
import random
import shutil
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import repair_bench as bench  # noqa: E402

SAMPLE = (
    'then save to "a.json"\n'
    'then save "b"\n'
    '  then save to "c.json"\n'
)


def diagnostic(start: int, end: int, code: str = "parse.foreign.pipe") -> dict:
    return {
        "severity": "error",
        "code": code,
        "message": "fixture",
        "span": {"start_byte": start, "end_byte": end, "line": 1, "column": 1, "end_line": 1, "end_column": 1, "precision": "exact"},
    }


class MutationTests(unittest.TestCase):
    def test_finds_only_save_to_statements_with_a_quoted_path(self):
        sites = bench.TAXONOMY["drop_save_to"].find(SAMPLE)
        self.assertEqual(len(sites), 2)

    def test_dropping_to_removes_exactly_the_word_and_space(self):
        sites = bench.TAXONOMY["drop_save_to"].find(SAMPLE)
        mutated, windows = bench.apply_sites(SAMPLE, sites)
        self.assertEqual(
            mutated,
            'then save "a.json"\nthen save "b"\n  then save "c.json"\n',
        )

    def test_each_window_covers_save_through_the_quote(self):
        sites = bench.TAXONOMY["drop_save_to"].find(SAMPLE)
        mutated, windows = bench.apply_sites(SAMPLE, sites)
        self.assertEqual(len(windows), 2)
        for start, end in windows:
            self.assertEqual(mutated[start:end], 'save "')

    def test_fixed_seed_gives_the_same_mutation(self):
        first = bench.choose_mutations(SAMPLE, random.Random(502), 3, ["drop_save_to"])
        second = bench.choose_mutations(SAMPLE, random.Random(502), 3, ["drop_save_to"])
        self.assertEqual(first, second)

    def test_mutation_count_is_within_the_requested_range(self):
        for seed in range(20):
            _, labels, _ = bench.choose_mutations(SAMPLE, random.Random(seed), 3, ["drop_save_to"])
            self.assertGreaterEqual(len(labels), 1)
            self.assertLessEqual(len(labels), 2)  # the sample has only two sites

    def test_text_without_sites_is_left_alone(self):
        text = 'then save "only.json"\n'
        mutated, labels, windows = bench.choose_mutations(text, random.Random(1), 3, ["drop_save_to"])
        self.assertEqual(mutated, text)
        self.assertEqual(labels, [])
        self.assertEqual(windows, [])


class ScoringTests(unittest.TestCase):
    def mutated_one(self):
        sites = bench.TAXONOMY["drop_save_to"].find(SAMPLE)[:1]
        mutated, windows = bench.apply_sites(SAMPLE, sites)
        return mutated, windows

    def test_diagnostic_covering_the_dropped_token_localises(self):
        mutated, windows = self.mutated_one()
        # The first window is "save \"" at character 5 to 11 of the mutated text.
        start, end = windows[0]
        diagnostics = [diagnostic(start, end)]
        self.assertTrue(bench.localised(diagnostics, mutated, windows))

    def test_diagnostic_elsewhere_does_not_localise(self):
        mutated, windows = self.mutated_one()
        far = len(mutated.encode("utf-8")) - 2
        self.assertFalse(bench.localised([diagnostic(far, far + 1)], mutated, windows))

    def test_zero_length_span_at_the_window_localises(self):
        mutated, windows = self.mutated_one()
        start, _ = bench.byte_window(mutated, windows[0])
        self.assertTrue(bench.localised([diagnostic(start, start)], mutated, windows))

    def test_missing_span_or_no_diagnostics_does_not_localise(self):
        mutated, windows = self.mutated_one()
        self.assertFalse(bench.localised([], mutated, windows))
        self.assertFalse(bench.localised([{"code": "parse.syntax", "severity": "error"}], mutated, windows))

    def test_only_the_first_diagnostic_counts_for_localisation(self):
        mutated, windows = self.mutated_one()
        start, end = windows[0]
        far = len(mutated.encode("utf-8")) - 2
        self.assertFalse(bench.localised([diagnostic(far, far + 1), diagnostic(start, end)], mutated, windows))

    def test_generic_codes_are_not_specific(self):
        self.assertFalse(bench.is_specific([]))
        self.assertFalse(bench.is_specific([diagnostic(0, 1, "check_failed")]))
        self.assertFalse(bench.is_specific([diagnostic(0, 1, "parse.syntax")]))
        self.assertTrue(bench.is_specific([diagnostic(0, 1, "parse.foreign.pipe")]))

    def test_report_metrics_follow_the_case_counts(self):
        cases = [
            {"mutations": [{"kind": "drop_save_to"}], "detected": True, "localised": True, "specific": True, "diagnostics": 1},
            {"mutations": [{"kind": "drop_save_to"}], "detected": True, "localised": False, "specific": False, "diagnostics": 3},
            {"mutations": [{"kind": "drop_save_to"}], "detected": False, "localised": False, "specific": False, "diagnostics": 0},
            {"mutations": [{"kind": "drop_save_to"}], "detected": False, "localised": False, "specific": False, "diagnostics": 0},
        ]
        report = bench.build_report("fake", 502, 3, ["drop_save_to"], 4, 0, cases)
        metrics = report["metrics"]
        self.assertEqual(metrics["detection_rate"], 0.5)
        self.assertEqual(metrics["localisation_rate"], 0.25)
        self.assertEqual(metrics["specificity_rate"], 0.5)
        self.assertEqual(metrics["diagnostics_per_mutation"], 1.0)
        self.assertEqual(report["corpus"]["mutated_programs"], 4)
        self.assertEqual(report["schema"], bench.SCHEMA)


class RatchetTests(unittest.TestCase):
    base = {"metrics": {"detection_rate": 0.9, "localisation_rate": 0.5, "specificity_rate": 0.8, "diagnostics_per_mutation": 2.0}}

    def test_equal_metrics_pass(self):
        self.assertEqual(bench.compare_to_baseline(dict(self.base["metrics"]), self.base), [])

    def test_better_metrics_pass(self):
        better = {"detection_rate": 1.0, "localisation_rate": 0.6, "specificity_rate": 0.9, "diagnostics_per_mutation": 1.0}
        self.assertEqual(bench.compare_to_baseline(better, self.base), [])

    def test_a_dropped_rate_fails(self):
        worse = dict(self.base["metrics"], localisation_rate=0.4)
        problems = bench.compare_to_baseline(worse, self.base)
        self.assertEqual(len(problems), 1)
        self.assertIn("localisation_rate dropped", problems[0])

    def test_a_cascade_increase_fails(self):
        worse = dict(self.base["metrics"], diagnostics_per_mutation=2.5)
        problems = bench.compare_to_baseline(worse, self.base)
        self.assertEqual(len(problems), 1)
        self.assertIn("diagnostics_per_mutation rose", problems[0])


class MainTests(unittest.TestCase):
    def test_missing_corpus_is_a_usage_error(self):
        code = bench.main(["--execute", "unused", "--corpus", str(Path(tempfile.gettempdir()) / "no-such-corpus-502")])
        self.assertEqual(code, 2)

    def test_bad_baseline_is_a_usage_error(self):
        scratch = tempfile.mkdtemp(prefix="repair-bench-test-")
        try:
            bad = Path(scratch) / "bad.json"
            bad.write_text("{not json", encoding="utf-8")
            code = bench.main(["--execute", "unused", "--corpus", scratch, "--baseline", str(bad)])
            self.assertEqual(code, 2)
        finally:
            shutil.rmtree(scratch, ignore_errors=True)


RICH_SAMPLE = (
    'accept name as text\n'
    'accept count as integer\n'
    'accept items as list of text from arguments\n'
    'use value 5 as answer\n'
    'run "ls" with arguments items and discard stderr and timeout 10\n'
    'pipe to "wc"\n'
    'run "grep" with pattern "x" and stderr to "err.txt"\n'
    'for each item in items\n'
    '  if item is "a"\n'
    '    run json.compact with document item\n'
    '  otherwise if item is "b"\n'
    '    run text.trim with value item\n'
    '  otherwise\n'
    '    run record.make with fields {}\n'
    'then save to "out.json"\n'
    'then append to "log.txt"\n'
)


class ForeignConstructCatalogTests(unittest.TestCase):
    def test_loads_repository_foreign_constructs_catalog(self):
        constructs = bench.load_foreign_constructs(bench.DEFAULT_FOREIGN_CONSTRUCTS)
        self.assertGreaterEqual(len(constructs), 20)
        ids = {c.id for c in constructs}
        codes = {c.code for c in constructs}
        self.assertIn("pipe", ids)
        self.assertIn("elif", ids)
        self.assertIn("save_missing_to", ids)
        self.assertIn("assignment_set_to", ids)
        self.assertIn("assignment_let_eq", ids)
        self.assertIn("type_alias_string", ids)
        self.assertIn("type_alias_int", ids)
        self.assertIn("arguments_ref_args", ids)
        self.assertIn("arguments_ref_argv", ids)
        self.assertIn("parse.foreign.pipe", codes)
        self.assertIn("parse.foreign.assignment", codes)
        self.assertIn("check.parameter.direct", codes)
        self.assertEqual(len(ids), len(constructs))

    def test_invalid_catalog_schema_raises(self):
        with tempfile.TemporaryDirectory(prefix="repair-bench-cat-") as scratch:
            bad = Path(scratch) / "bad.json"
            bad.write_text(json.dumps({"schema": "wrong.v1", "constructs": []}), encoding="utf-8")
            with self.assertRaises(ValueError):
                bench.load_foreign_constructs(bad)

    def test_duplicate_construct_id_raises(self):
        with tempfile.TemporaryDirectory(prefix="repair-bench-cat-") as scratch:
            dup_entry = {
                "id": "dup",
                "code": "parse.foreign.pipe",
                "pattern": "|",
                "execute_form": "pipe to",
                "message_contains": "pipe to",
                "example": 'run "ls" | "wc"\n',
                "fixable": True,
                "expected_fix": 'run "ls"\npipe to "wc"\n',
                "checks_after_fix": True,
            }
            bad = Path(scratch) / "dup.json"
            bad.write_text(
                json.dumps({"schema": bench.FOREIGN_CONSTRUCTS_SCHEMA, "constructs": [dup_entry, dup_entry]}),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                bench.load_foreign_constructs(bad)


class ExtendedTaxonomyTests(unittest.TestCase):
    def _apply_one(self, kind: str, text: str = RICH_SAMPLE) -> tuple[str, list[tuple[str, int, int]]]:
        return bench.choose_mutations(text, random.Random(502), 1, [kind])[:2]

    def test_every_taxonomy_kind_hits_rich_sample(self):
        for kind in sorted(bench.TAXONOMY):
            mutated, labels = self._apply_one(kind)
            self.assertEqual(len(labels), 1, f"{kind} did not match RICH_SAMPLE")
            self.assertNotEqual(mutated, RICH_SAMPLE, f"{kind} left text unchanged")

    def test_drop_append_to(self):
        mutated, labels = self._apply_one("drop_append_to")
        self.assertEqual(labels[0][0], "drop_append_to")
        self.assertIn('then append "log.txt"', mutated)

    def test_typo_applet_and_parameter(self):
        mut_app, _ = self._apply_one("typo_applet")
        self.assertNotEqual(mut_app, RICH_SAMPLE)
        mut_param, _ = self._apply_one("typo_parameter")
        self.assertNotEqual(mut_param, RICH_SAMPLE)

    def test_wrong_suffix_order_swaps_canonical_pair(self):
        snippet = 'run "ls" and discard stderr and timeout 10\n'
        mutated, labels = self._apply_one("wrong_suffix_order", snippet)
        self.assertEqual(len(labels), 1)
        self.assertIn("and timeout 10 and discard stderr", mutated)
        # Already out-of-order pair should not be mutated again.
        _, none_labels = self._apply_one("wrong_suffix_order", mutated)
        self.assertEqual(none_labels, [])

    def test_foreign_control_and_assignment_mutations(self):
        self.assertIn("elif ", self._apply_one("foreign_elif")[0])
        self.assertIn("\n  else\n", self._apply_one("foreign_else")[0])
        self.assertIn("for item in items", self._apply_one("foreign_for_in")[0])
        self.assertIn("set answer to 5", self._apply_one("foreign_assignment_set")[0])
        self.assertIn("let answer = 5", self._apply_one("foreign_assignment_let")[0])

    def test_foreign_redirect_pipe_type_and_arguments_mutations(self):
        self.assertIn('> "out.json"', self._apply_one("foreign_redirect_stdout_save")[0])
        self.assertIn('>> "log.txt"', self._apply_one("foreign_redirect_stdout_append")[0])
        self.assertIn("2>/dev/null", self._apply_one("foreign_redirect_stderr_discard")[0])
        self.assertIn('2>"err.txt"', self._apply_one("foreign_redirect_stderr_file")[0])
        self.assertIn('| "wc"', self._apply_one("foreign_pipe")[0])
        self.assertIn("accept name as string", self._apply_one("foreign_type_alias_string")[0])
        self.assertIn("accept count as int", self._apply_one("foreign_type_alias_int")[0])
        self.assertIn("with args ", self._apply_one("foreign_arguments_param_args")[0])
        self.assertIn("with argv ", self._apply_one("foreign_arguments_param_argv")[0])
        self.assertIn("with arguments args", self._apply_one("foreign_arguments_ref_args")[0])
        self.assertIn("with arguments argv", self._apply_one("foreign_arguments_ref_argv")[0])

    def test_full_taxonomy_generation_is_deterministic_with_fixed_seed(self):
        all_kinds = sorted(bench.TAXONOMY)
        first = bench.choose_mutations(RICH_SAMPLE, random.Random(1337), 3, all_kinds)
        second = bench.choose_mutations(RICH_SAMPLE, random.Random(1337), 3, all_kinds)
        self.assertEqual(first, second)
        self.assertGreaterEqual(len(first[1]), 1)
        self.assertLessEqual(len(first[1]), 3)


class CategoryBreakdownAndProtocolTests(unittest.TestCase):
    def test_report_protocol_and_category_rate_math(self):
        cases = [
            {
                "mutations": [{"kind": "drop_save_to", "code": "parse.foreign.save_missing_to"}],
                "expected_codes": ["parse.foreign.save_missing_to"],
                "detected": True,
                "localised": True,
                "specific": True,
                "fix_proposed": True,
                "repaired_clean": True,
                "diagnostics": 1,
            },
            {
                "mutations": [{"kind": "drop_append_to", "code": "parse.foreign.save_missing_to"}],
                "expected_codes": ["parse.foreign.save_missing_to"],
                "detected": True,
                "localised": True,
                "specific": True,
                "fix_proposed": True,
                "repaired_clean": False,
                "diagnostics": 1,
            },
            {
                "mutations": [{"kind": "foreign_elif", "code": "parse.foreign.elif"}],
                "expected_codes": ["parse.foreign.elif"],
                "detected": True,
                "localised": True,
                "specific": True,
                "fix_proposed": True,
                "repaired_clean": True,
                "diagnostics": 1,
            },
            {
                "mutations": [{"kind": "typo_applet", "code": "applet.unknown"}],
                "expected_codes": ["applet.unknown"],
                "detected": False,
                "localised": False,
                "specific": False,
                "fix_proposed": False,
                "repaired_clean": False,
                "diagnostics": 0,
            },
        ]
        report = bench.build_report("mock", 502, 3, sorted(bench.TAXONOMY), 4, 0, cases)
        self.assertEqual(report["protocol"], "execute.repair-bench/1")
        self.assertEqual(report["schema"], bench.SCHEMA)
        self.assertEqual(report["metrics"]["detection_rate"], 0.75)
        self.assertEqual(report["metrics"]["fix_proposed_rate"], 1.0)
        self.assertEqual(report["metrics"]["repair_rate"], 0.5)

        by_code = {c["code"]: c for c in report["categories"]}
        self.assertEqual(
            by_code["parse.foreign.save_missing_to"],
            {
                "code": "parse.foreign.save_missing_to",
                "mutated": 2,
                "detected": 2,
                "fix_proposed": 2,
                "repaired_clean": 1,
                "detection_rate": 1.0,
                "repair_rate": 0.5,
            },
        )
        self.assertEqual(by_code["parse.foreign.elif"]["repair_rate"], 1.0)
        self.assertEqual(by_code["applet.unknown"]["repair_rate"], 0.0)

        md = bench.render_markdown(report)
        self.assertIn("execute.repair-bench/1", md)
        self.assertIn("| `parse.foreign.save_missing_to` | 2 | 2 | 2 | 1 | 0.5000 |", md)


class ThresholdAndMockedE2ETests(unittest.TestCase):
    def test_thresholds_pass_and_fail(self):
        metrics = {"detection_rate": 0.9, "repair_rate": 0.6}
        self.assertEqual(
            bench.check_thresholds(metrics, min_repair_rate=0.6, min_detection_rate=0.9),
            [],
        )
        problems = bench.check_thresholds(metrics, min_repair_rate=0.75, min_detection_rate=0.95)
        self.assertEqual(len(problems), 2)
        self.assertIn("detection_rate below threshold", problems[0])
        self.assertIn("repair_rate below threshold", problems[1])

    def test_mocked_checker_and_fixer_with_catalog(self):
        with tempfile.TemporaryDirectory(prefix="repair-bench-mock-") as scratch:
            corpus = Path(scratch) / "corpus"
            corpus.mkdir()
            (corpus / "sample.program").write_text(RICH_SAMPLE, encoding="utf-8")

            def mock_checker(path: Path, _timeout: int) -> tuple[bool, list[dict]]:
                text = path.read_text(encoding="utf-8")
                if text == RICH_SAMPLE:
                    return False, []
                diag = {
                    "severity": "error",
                    "code": "parse.foreign.save_missing_to",
                    "message": "use `then save to`",
                    "span": {"start_byte": 0, "end_byte": max(1, len(text))},
                    "fixes": [{"message": "fix it", "edits": []}] if "&&" not in text else [],
                }
                return True, [diag]

            def mock_fixer(path: Path, _timeout: int) -> tuple[bool, list[dict], int, str]:
                text = path.read_text(encoding="utf-8")
                if "&&" in text:
                    return True, [{"severity": "error", "code": "parse.foreign.compound_condition"}], 0, text
                return False, [], 1, text + "# fixed\n"

            report = bench.run_benchmark(
                "mock",
                corpus,
                seed=502,
                max_mutations=1,
                timeout=30,
                kinds=["drop_save_to"],
                include_catalog=True,
                checker=mock_checker,
                fixer=mock_fixer,
            )
            self.assertEqual(report["protocol"], "execute.repair-bench/1")
            self.assertEqual(report["corpus"]["clean"], 1)
            self.assertEqual(report["corpus"]["catalog_cases"], 25)
            self.assertEqual(report["corpus"]["mutated_programs"], 26)
            self.assertEqual(report["metrics"]["detection_rate"], 1.0)
            self.assertEqual(report["metrics"]["localisation_rate"], 1.0)
            # Only the single `&&` catalog entry remains unfixed.
            self.assertEqual(report["metrics"]["repair_rate"], round(25 / 26, 4))

    def test_main_dry_run_emits_json_and_markdown_without_execute(self):
        with tempfile.TemporaryDirectory(prefix="repair-bench-dry-") as scratch:
            corpus = Path(scratch) / "corpus"
            corpus.mkdir()
            (corpus / "sample.program").write_text(RICH_SAMPLE, encoding="utf-8")
            report_path = Path(scratch) / "report.json"
            md_path = Path(scratch) / "summary.md"
            out = io.StringIO()
            with redirect_stdout(out):
                code = bench.main(
                    [
                        "--dry-run",
                        "--include-catalog",
                        "--corpus",
                        str(corpus),
                        "--kinds",
                        "drop_save_to,foreign_elif",
                        "--format",
                        "json",
                        "--report",
                        str(report_path),
                        "--markdown",
                        str(md_path),
                    ]
                )
            self.assertEqual(code, 0)
            data = json.loads(out.getvalue())
            self.assertEqual(data["protocol"], "execute.repair-bench/1")
            self.assertTrue(data["dry_run"])
            self.assertEqual(data["corpus"]["catalog_cases"], 25)
            self.assertEqual(json.loads(report_path.read_text(encoding="utf-8")), data)
            self.assertIn("## Per-Category Breakdown", md_path.read_text(encoding="utf-8"))

    def test_main_threshold_exit_codes_with_mock_script(self):
        with tempfile.TemporaryDirectory(prefix="repair-bench-cli-") as scratch:
            corpus = Path(scratch) / "corpus"
            corpus.mkdir()
            (corpus / "a.program").write_text('run "true"\nthen save to "a.json"\n', encoding="utf-8")
            (corpus / "b.program").write_text('run "true"\nthen save to "b.json"\n', encoding="utf-8")
            mock_exec = Path(scratch) / "mock_execute.py"
            mock_exec.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "fix = '--fix' in args\n"
                "target = pathlib.Path(args[-1])\n"
                "text = target.read_text(encoding='utf-8')\n"
                "if 'then save \"' in text:\n"
                "    if fix and 'a.json' in text:\n"
                "        target.write_text(text.replace('then save \"', 'then save to \"'), encoding='utf-8')\n"
                "        print('applied 1 machine fix(es) to ' + str(target), file=sys.stderr)\n"
                "        print(json.dumps({'diagnostics': []}))\n"
                "        sys.exit(0)\n"
                "    diag = {'severity': 'error', 'code': 'parse.foreign.save_missing_to', "
                "'span': {'start_byte': text.index('save '), 'end_byte': text.index('save ') + 6}, "
                "'fixes': [{'message': 'insert to', 'edits': []}]}\n"
                "    print(json.dumps({'diagnostics': [diag]}))\n"
                "    sys.exit(1)\n"
                "print(json.dumps({'diagnostics': []}))\n"
                "sys.exit(0)\n",
                encoding="utf-8",
            )
            mock_exec.chmod(mock_exec.stat().st_mode | stat.S_IXUSR)

            with redirect_stdout(io.StringIO()):
                pass_code = bench.main(
                    [
                        "--execute",
                        str(mock_exec),
                        "--corpus",
                        str(corpus),
                        "--kinds",
                        "drop_save_to",
                        "--min-detection-rate",
                        "1.0",
                        "--min-repair-rate",
                        "0.5",
                    ]
                )
            self.assertEqual(pass_code, 0)

            err = io.StringIO()
            with redirect_stdout(io.StringIO()), redirect_stderr(err):
                fail_code = bench.main(
                    [
                        "--execute",
                        str(mock_exec),
                        "--corpus",
                        str(corpus),
                        "--kinds",
                        "drop_save_to",
                        "--min-repair-rate",
                        "0.9",
                    ]
                )
            self.assertEqual(fail_code, 1)
            self.assertIn("repair_rate below threshold: 0.5 < 0.9", err.getvalue())

            with redirect_stderr(io.StringIO()):
                bad_rate_code = bench.main(
                    [
                        "--dry-run",
                        "--corpus",
                        str(corpus),
                        "--min-repair-rate",
                        "1.5",
                    ]
                )
            self.assertEqual(bad_rate_code, 2)


EXECUTE_BIN = os.environ.get("EXECUTE_BIN", "")


@unittest.skipUnless(EXECUTE_BIN and Path(EXECUTE_BIN).is_file(), "set EXECUTE_BIN to a built execute binary")
class EndToEndTests(unittest.TestCase):
    def test_dropped_to_is_detected_and_localised_on_one_program(self):
        source = ROOT_EXAMPLE
        scratch = tempfile.mkdtemp(prefix="repair-bench-e2e-")
        try:
            corpus = Path(scratch) / "corpus"
            corpus.mkdir()
            shutil.copy(source, corpus / source.name)
            report = bench.run_benchmark(EXECUTE_BIN, corpus, seed=502, max_mutations=1, timeout=120)
            self.assertEqual(report["corpus"]["clean"], 1)
            self.assertEqual(report["corpus"]["mutated_programs"], 1)
            self.assertEqual(report["metrics"]["detection_rate"], 1.0)
            self.assertEqual(report["metrics"]["localisation_rate"], 1.0)
        finally:
            shutil.rmtree(scratch, ignore_errors=True)


ROOT_EXAMPLE = bench.ROOT / "examples" / "ai-gauntlet" / "001-log-errors.program"


if __name__ == "__main__":
    unittest.main()
