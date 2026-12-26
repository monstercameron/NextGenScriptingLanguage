"""Tests for tools/example_lint.py. Run with: python3 -m unittest -v tools/test_example_lint.py"""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import example_lint as gate  # noqa: E402


def rules_for(text: str) -> list[str]:
    return [f["rule"] for f in gate.analyze_text("fixture.program", text)]


def findings_for_rule(text: str, rule: str) -> list[dict]:
    return [f for f in gate.analyze_text("fixture.program", text) if f["rule"] == rule]


class RuleTests(unittest.TestCase):
    def test_jq_object_build_with_bindings_is_flagged(self):
        text = (
            'execute 1\n'
            'then jq with flags ["-n", "-c", "--arg", "label", label] '
            'and filter "{label:$label}" as out\n'
        )
        self.assertIn("example.jq_object_build", rules_for(text))

    def test_jq_without_object_build_is_not_flagged(self):
        text = (
            'execute 1\n'
            'run jq with flags ["-n", "-r", "--arg", "draft", draft] and filter "$draft" as out\n'
        )
        self.assertNotIn("example.jq_object_build", rules_for(text))

    def test_jq_object_filter_without_arg_is_not_flagged(self):
        text = 'execute 1\nrun jq with flags ["-c"] and filter "{a:.b}" as out\n'
        self.assertNotIn("example.jq_object_build", rules_for(text))

    def test_printf_only_to_bind_is_flagged(self):
        text = 'execute 1\nthen "printf" with arguments ["%s", evidence] as bounded\n'
        self.assertIn("example.printf_bind", rules_for(text))

    def test_printf_that_prints_is_not_flagged(self):
        text = 'execute 1\nrun printf with message "all records processed"\n'
        self.assertNotIn("example.printf_bind", rules_for(text))

    def test_printf_json_construction_is_flagged(self):
        cases = [
            'execute 1\nrun "printf" with arguments ["{\\"name\\": \\"%s\\"}", name] as body\n',
            'execute 1\nrun "printf" with arguments ["{\\"count\\": %d}", n] as body\n',
            'execute 1\nrun "printf" with arguments ["{\\"ok\\": true}"]\n',
            'execute 1\nrun printf with arguments ["{\\"%s\\": \\"%s\\"}", k, v] as obj\n',
        ]
        for text in cases:
            with self.subTest(text=text):
                self.assertIn("example.printf_json", rules_for(text))

    def test_printf_non_json_is_not_flagged_as_printf_json(self):
        cases = [
            'execute 1\nrun "printf" with arguments ["hl.workspace_rule({ workspace = \\"%s\\" })", ws]\n',
            'execute 1\nrun "printf" with arguments ["hello: %s", name]\n',
        ]
        for text in cases:
            with self.subTest(text=text):
                self.assertNotIn("example.printf_json", rules_for(text))

    def test_shell_out_is_flagged(self):
        cases = [
            'execute 1\nrun "sh" with arguments ["-c", "echo hi"]\n',
            'execute 1\nrun "/bin/bash" with flags ["-lc"] and arguments ["ls"]\n',
            'execute 1\nthen bash with arguments ["--command", "cat"]\n',
            'execute 1\nrun "cmd.exe" with arguments ["/c", "dir"]\n',
            'execute 1\npipe to "zsh" with arguments ["-ec", "cat"]\n',
        ]
        for text in cases:
            with self.subTest(text=text):
                self.assertIn("example.shell_out", rules_for(text))

    def test_shell_script_invocation_and_non_shell_are_not_flagged(self):
        cases = [
            'execute 1\nrun "sh" with arguments ["scripts/run.sh"]\n',
            'execute 1\nrun "grep" with flags ["-c"] and path "input.txt"\n',
            'execute 1\nrun "git" with arguments ["status", "--short"]\n',
        ]
        for text in cases:
            with self.subTest(text=text):
                self.assertNotIn("example.shell_out", rules_for(text))

    def test_text_concat_building_json_is_flagged(self):
        text = 'execute 1\nrun text.concat with parts ["{\\"label\\":\\"", label, "\\"}"] as body\n'
        self.assertIn("example.text_concat_json", rules_for(text))

    def test_text_concat_plain_text_is_not_flagged(self):
        text = (
            'execute 1\n'
            'run text.concat with parts ["hello", "graph"] and separator " " as joined\n'
        )
        self.assertNotIn("example.text_concat_json", rules_for(text))

    def test_text_concat_chain_same_separator_is_flagged(self):
        text = (
            'execute 1\n'
            'run text.concat with parts ["a", "b"] and separator " " as first\n'
            'run text.concat with parts [first, "c"] and separator " " as second\n'
            'use value second\n'
        )
        hits = findings_for_rule(text, "example.text_concat_chain")
        self.assertEqual([h["line"] for h in hits], [3])

    def test_text_concat_chain_default_empty_separator_is_flagged(self):
        text = (
            'execute 1\n'
            'run text.concat with parts [a, b] as ab\n'
            'run text.concat with parts [ab, c] as abc\n'
            'use value abc\n'
        )
        hits = findings_for_rule(text, "example.text_concat_chain")
        self.assertEqual([h["line"] for h in hits], [3])

    def test_text_concat_single_part_is_flagged(self):
        text = 'execute 1\nrun text.concat with parts [only_one] as copied\nuse value copied\n'
        hits = findings_for_rule(text, "example.text_concat_chain")
        self.assertEqual([h["line"] for h in hits], [2])

    def test_text_concat_different_separator_and_accumulator_not_flagged(self):
        text = (
            'execute 1\n'
            'run text.concat with parts [a, b] and separator " " as traits\n'
            'run text.concat with parts [label, traits] and separator ": " as criterion\n'
            'run text.concat with parts [criterion, item] and separator "\\n" as criterion\n'
            'use value criterion\n'
        )
        self.assertNotIn("example.text_concat_chain", rules_for(text))

    def test_hardcoded_tmp_is_flagged_and_non_tmp_is_not(self):
        flagged = [
            'execute 1\naccept p as text with default "/tmp/demo.log"\n',
            'execute 1\nuse value "/tmp" as runtime\n',
        ]
        for text in flagged:
            with self.subTest(text=text):
                self.assertIn("example.hardcoded_tmp", rules_for(text))

        allowed_cases = [
            'execute 1\n# mentions /tmp/in-a-comment\nuse value "/var/tmp/ok"\n',
            'execute 1\nuse value "/home/user/tmpfile"\n',
        ]
        for text in allowed_cases:
            with self.subTest(text=text):
                self.assertNotIn("example.hardcoded_tmp", rules_for(text))

    def test_missing_and_malformed_execute_header(self):
        self.assertEqual(
            [f["line"] for f in findings_for_rule('use value "hi"\n', "example.missing_header")],
            [1],
        )
        self.assertEqual(
            [
                f["line"]
                for f in findings_for_rule('execute 2\nuse value "hi"\n', "example.missing_header")
            ],
            [1],
        )
        self.assertEqual(
            [
                f["line"]
                for f in findings_for_rule(
                    'use value "hi"\nexecute 1\n', "example.missing_header"
                )
            ],
            [2],
        )
        self.assertNotIn(
            "example.missing_header",
            rules_for('# intro comment\nexecute 1 # v1\nuse value "hi"\n'),
        )
        self.assertNotIn("example.missing_header", rules_for("# comment only\n\n"))

    def test_unannotated_allow_is_flagged_and_annotated_is_not(self):
        bare = 'execute 1\nrun tool with path p as x # execute-allow: example.unread_binding\n'
        punct_only = (
            'execute 1\nrun tool with path p as x # execute-allow: example.unread_binding -\n'
        )
        comma_bare = (
            'execute 1\nrun tool with path p as x '
            '# execute-allow: example.unread_binding, example.printf_bind\n'
        )
        self.assertIn("example.unannotated_allow", rules_for(bare))
        self.assertIn("example.unannotated_allow", rules_for(punct_only))
        self.assertIn("example.unannotated_allow", rules_for(comma_bare))

        annotated = (
            'execute 1\nrun tool with path p as x '
            '# execute-allow: example.unread_binding intentional capture\n'
        )
        self.assertNotIn("example.unannotated_allow", rules_for(annotated))

    def test_unread_binding_is_flagged_and_read_binding_is_not(self):
        text = (
            'execute 1\n'
            'run tool.a with path p as used\n'
            'run tool.b with path used as other\n'
            'run tool.c with path other as never\n'
        )
        findings = gate.analyze_text("fixture.program", text)
        unread = [f["line"] for f in findings if f["rule"] == "example.unread_binding"]
        self.assertEqual(unread, [4])

    def test_accept_type_words_are_not_bindings(self):
        text = (
            'execute 1\n'
            'accept workspace_path as text with default "workspace.txt"\n'
            'read workspace_path as workspace\n'
            'then encode score as json\n'
        )
        self.assertEqual(
            [
                f["line"]
                for f in gate.analyze_text("fixture.program", text)
                if f["rule"] == "example.unread_binding"
            ],
            [3],
        )

    def test_hash_inside_string_is_not_a_comment(self):
        code, comment = gate.split_comment('run tool with text "a # b" as x\n')
        self.assertEqual(comment, "")
        self.assertIn('"a # b"', code)


class AllowTests(unittest.TestCase):
    def test_own_allow_comment_suppresses_the_finding(self):
        text = (
            'execute 1\n'
            'then "printf" with arguments ["%s", e] as bounded '
            '# execute-allow: example.printf_bind keep\n'
        )
        self.assertNotIn("example.printf_bind", rules_for(text))

    def test_existing_unused_binding_allow_suppresses_unread(self):
        text = (
            'execute 1\n'
            'run tool with path p as bounded # execute-allow: lint.unused_binding intentional\n'
        )
        self.assertNotIn("example.unread_binding", rules_for(text))

    def test_comma_separated_allow_suppresses_both_rules(self):
        text = (
            'execute 1\n'
            'run "printf" with arguments ["%s", e] as bounded '
            '# execute-allow: example.printf_bind, example.unread_binding fixture\n'
        )
        self.assertNotIn("example.printf_bind", rules_for(text))
        self.assertNotIn("example.unread_binding", rules_for(text))

    def test_allow_for_another_rule_does_not_suppress(self):
        text = (
            'execute 1\n'
            'run tool with path p as bounded # execute-allow: example.printf_bind other\n'
        )
        self.assertIn("example.unread_binding", rules_for(text))

    def test_unannotated_allow_cannot_suppress_itself(self):
        text = (
            'execute 1\n'
            'use value "ok" # execute-allow: example.unannotated_allow\n'
        )
        self.assertIn("example.unannotated_allow", rules_for(text))

    def test_missing_header_allow_comment_suppresses(self):
        text = '# execute-allow: example.missing_header legacy fragment\nuse value "ok"\n'
        self.assertNotIn("example.missing_header", rules_for(text))


class TreeAndRatchetTests(unittest.TestCase):
    def make_root(self, tmp: str, program: str) -> Path:
        root = Path(tmp)
        (root / "examples").mkdir()
        (root / "tools").mkdir()
        (root / "examples" / "one.program").write_text(program, encoding="utf-8")
        return root

    def run_main(self, args: list[str]) -> tuple[int, str, str]:
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = gate.main(args)
        return code, stdout.getvalue(), stderr.getvalue()

    def test_one_jq_object_build_fixture_reports_one_finding(self):
        program = (
            'accept label as text with default "x"\n'
            'run jq with flags ["-n", "-c", "--arg", "label", label] '
            'and filter "{label:$label}" as out\n'
            "then encode out as json\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = self.make_root(tmp, program)
            findings = gate.lint_tree(root)
            jq_findings = [f for f in findings if f["rule"] == "example.jq_object_build"]
            self.assertEqual(len(jq_findings), 1)
            self.assertEqual(jq_findings[0]["path"], "examples/one.program")
            self.assertEqual(jq_findings[0]["line"], 2)

    def test_update_then_check_passes_and_growth_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self.make_root(
                tmp, 'execute 1\nthen "printf" with arguments ["%s", e] as bounded\n'
            )
            baseline = root / "tools" / "example_lint_baseline.json"
            self.assertEqual(self.run_main(["--root", str(root), "--update-baseline"])[0], 0)
            self.assertEqual(self.run_main(["--root", str(root)])[0], 0)
            (root / "examples" / "two.program").write_text(
                'execute 1\nthen "printf" with arguments ["%s", e] as bounded\n', encoding="utf-8"
            )
            code, _out, err = self.run_main(["--root", str(root)])
            self.assertEqual(code, 1)
            self.assertIn("example.printf_bind", err)
            self.assertTrue(baseline.exists())

    def test_write_baseline_and_custom_baseline_and_shrinkage_notice(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self.make_root(
                tmp, 'execute 1\nrun "sh" with arguments ["-c", "echo hi"]\n'
            )
            custom = root / "custom-baseline.json"
            code, _out, _err = self.run_main(
                ["--root", str(root), "--baseline", str(custom), "--write-baseline"]
            )
            self.assertEqual(code, 0)
            self.assertTrue(custom.exists())

            # Remove the violation so baseline debt shrinks.
            (root / "examples" / "one.program").write_text(
                'execute 1\nrun "echo" with arguments ["hi"]\n', encoding="utf-8"
            )
            code, out, _err = self.run_main(["--root", str(root), "--baseline", str(custom)])
            self.assertEqual(code, 0)
            self.assertIn("lower: run --write-baseline", out)
            self.assertIn("baseline debt shrank", out)

            # JSON report records shrinkage explicitly.
            code, out, _err = self.run_main(
                ["--root", str(root), "--baseline", str(custom), "--json"]
            )
            self.assertEqual(code, 0)
            payload = json.loads(out)
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["grew"], [])
            self.assertIn("example.shell_out", payload["shrank"])

    def test_strict_mode_fails_on_any_finding_and_passes_when_clean(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self.make_root(
                tmp, 'execute 1\nuse value "/tmp/file"\n'
            )
            code, out, _err = self.run_main(["--root", str(root), "--strict", "--json"])
            self.assertEqual(code, 1)
            payload = json.loads(out)
            self.assertTrue(payload["strict"])
            self.assertFalse(payload["ok"])
            self.assertEqual(payload["total"], 1)
            self.assertEqual(payload["grew"], ["example.hardcoded_tmp"])

            (root / "examples" / "one.program").write_text(
                'execute 1\nuse value "ok"\n', encoding="utf-8"
            )
            code, out, _err = self.run_main(["--root", str(root), "--strict", "--json"])
            self.assertEqual(code, 0)
            payload = json.loads(out)
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["total"], 0)
            self.assertEqual(payload["findings"], [])

    def test_json_report_format_for_baseline_and_growth(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self.make_root(tmp, 'execute 1\nuse value "ok"\n')
            baseline = root / "tools" / "example_lint_baseline.json"
            code, out, _err = self.run_main(
                ["--root", str(root), "--baseline", str(baseline), "--write-baseline", "--json"]
            )
            self.assertEqual(code, 0)
            wrote = json.loads(out)
            self.assertTrue(wrote["ok"])
            self.assertEqual(wrote["version"], 1)
            self.assertEqual(wrote["corpus"], "examples")
            self.assertEqual(wrote["files_scanned"], 1)
            self.assertEqual(set(wrote["counts"].keys()), set(gate.RULES))

            (root / "examples" / "two.program").write_text(
                'execute 1\nrun "bash" with arguments ["-c", "true"]\n', encoding="utf-8"
            )
            code, out, _err = self.run_main(
                ["--root", str(root), "--baseline", str(baseline), "--json"]
            )
            self.assertEqual(code, 1)
            report = json.loads(out)
            self.assertFalse(report["ok"])
            self.assertFalse(report["strict"])
            self.assertEqual(report["files_scanned"], 2)
            self.assertEqual(report["grew"], ["example.shell_out"])
            self.assertEqual(report["shrank"], [])
            self.assertEqual(report["total"], 1)
            self.assertEqual(len(report["findings"]), 1)
            self.assertEqual(report["findings"][0]["rule"], "example.shell_out")
            self.assertEqual(report["findings"][0]["path"], "examples/two.program")
            self.assertEqual(report["findings"][0]["line"], 2)

    def test_missing_baseline_is_a_usage_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self.make_root(tmp, "execute 1\nrun tool with path p as q\n")
            self.assertEqual(self.run_main(["--root", str(root)])[0], 2)
            code, out, _err = self.run_main(["--root", str(root), "--json"])
            self.assertEqual(code, 2)
            payload = json.loads(out)
            self.assertFalse(payload["ok"])
            self.assertIn("cannot read baseline", payload["error"])

    def test_committed_baseline_matches_examples_corpus(self):
        repo = Path(__file__).resolve().parent.parent
        baseline_path = repo / "tools" / "example_lint_baseline.json"
        counts = gate.count_by_rule(gate.lint_tree(repo))
        baseline = gate.load_baseline(baseline_path)
        for rule in gate.RULES:
            self.assertLessEqual(counts[rule], baseline[rule], rule)
        code, _out, _err = self.run_main(
            ["--root", str(repo), "--baseline", str(baseline_path)]
        )
        self.assertEqual(code, 0)


if __name__ == "__main__":
    unittest.main()
