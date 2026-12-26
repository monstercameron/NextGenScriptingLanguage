#!/usr/bin/env python3
"""Regression checks for the calibration and threshold report (#380).

The fixture is ten synthetic cases with known outcomes, built so the accuracy,
the expected calibration error and the threshold sweep can be worked out by hand:

    5 cases at confidence 0.95, 4 correct  -> bin 9: gap 0.15, weight 0.5
    3 cases at confidence 0.75, 3 correct  -> bin 7: gap 0.25, weight 0.3
    2 cases at confidence 0.25, 1 correct  -> bin 2: gap 0.25, weight 0.2

Accuracy is 8/10 = 0.8. ECE is 0.5*0.15 + 0.3*0.25 + 0.2*0.25 = 0.2.
At threshold 0.8 the accepted cases are the five at 0.95 (coverage 0.5, accuracy 0.8).
At threshold 0.75 eight cases are accepted with seven correct (accuracy 0.875).
"""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import model_eval_report as report_tool


FIXTURE = (
    [{"id": f"hi-{i}", "confidence": 0.95, "correct": i < 4} for i in range(5)]
    + [{"id": f"mid-{i}", "confidence": 0.75, "correct": True} for i in range(3)]
    + [
        {"id": "lo-0", "confidence": 0.25, "correct": True},
        {"id": "lo-1", "confidence": 0.25, "correct": False},
    ]
)


def fixture_pairs() -> list[tuple[float, bool]]:
    return report_tool.load_cases(FIXTURE)


class AccuracyAndCalibrationTest(unittest.TestCase):
    def test_accuracy_is_exact(self) -> None:
        self.assertAlmostEqual(report_tool.accuracy(fixture_pairs()), 0.8, places=12)

    def test_ece_matches_hand_computed_value(self) -> None:
        ece, reliability = report_tool.expected_calibration_error(fixture_pairs(), bins=10)
        self.assertAlmostEqual(ece, 0.2, places=12)
        occupied = [b for b in reliability if b["count"]]
        self.assertEqual([b["count"] for b in occupied], [2, 3, 5])

    def test_expected_and_predicted_form_matches_correct_flag(self) -> None:
        cases = [
            {"confidence": 0.95, "expected": "A", "predicted": "A"},
            {"confidence": 0.95, "expected": "B", "predicted": "B"},
            {"confidence": 0.95, "expected": "A", "predicted": "B"},
            {"confidence": 0.5, "expected": "A", "predicted": "A"},
        ]
        pairs = report_tool.load_cases(cases)
        self.assertEqual([ok for _, ok in pairs], [True, True, False, True])

    def test_empty_input_has_no_accuracy(self) -> None:
        self.assertIsNone(report_tool.accuracy([]))
        ece, _ = report_tool.expected_calibration_error([], bins=10)
        self.assertIsNone(ece)


class ThresholdSweepTest(unittest.TestCase):
    def test_sweep_at_0_8_keeps_exactly_the_five_high_cases(self) -> None:
        rows = report_tool.threshold_sweep(fixture_pairs(), [0.8])
        self.assertEqual(rows[0]["accepted"], 5)
        self.assertAlmostEqual(rows[0]["coverage"], 0.5, places=12)
        self.assertAlmostEqual(rows[0]["accuracy_on_accepted"], 0.8, places=12)

    def test_sweep_at_0_75_accepts_eight_with_seven_correct(self) -> None:
        rows = report_tool.threshold_sweep(fixture_pairs(), [0.75])
        self.assertEqual(rows[0]["accepted"], 8)
        self.assertAlmostEqual(rows[0]["accuracy_on_accepted"], 0.875, places=12)

    def test_recommended_threshold_is_lowest_meeting_target(self) -> None:
        sweep = report_tool.threshold_sweep(fixture_pairs(), [0.25, 0.75, 0.95])
        self.assertEqual(report_tool.recommended_threshold(sweep, 0.85)["threshold"], 0.75)
        self.assertEqual(report_tool.recommended_threshold(sweep, 0.8)["threshold"], 0.25)
        self.assertIsNone(report_tool.recommended_threshold(sweep, 0.95))

    def test_wilson_interval_bounds(self) -> None:
        low, high = report_tool.wilson_interval(4, 5)
        self.assertTrue(0.3 < low < 0.45, low)
        self.assertTrue(0.95 < high <= 1.0, high)
        self.assertEqual(report_tool.wilson_interval(0, 0), (0.0, 1.0))
        self.assertEqual(report_tool.wilson_interval(0, 10)[0], 0.0)


class ReportAndGateTest(unittest.TestCase):
    def test_build_report_carries_the_fixture_numbers(self) -> None:
        report = report_tool.build_report(fixture_pairs(), target=0.85)
        self.assertEqual(report["cases"], 10)
        self.assertAlmostEqual(report["accuracy"], 0.8, places=12)
        self.assertAlmostEqual(report["ece"], 0.2, places=12)
        self.assertAlmostEqual(report["recommended"]["threshold"], 0.75, places=12)

    def test_invalid_confidence_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            report_tool.load_cases([{"confidence": 1.5, "correct": True}])
        with self.assertRaises(ValueError):
            report_tool.load_cases([{"confidence": True, "correct": True}])

    def _run_gate(self, extra: list[str]) -> tuple[int, str]:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "cases.json"
            path.write_text(json.dumps({"cases": FIXTURE}), encoding="utf-8")
            err = io.StringIO()
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err):
                code = report_tool.main([str(path), *extra])
        return code, err.getvalue()

    def test_gate_passes_when_requirement_holds(self) -> None:
        code, err = self._run_gate(["--threshold", "0.8", "--require", "accuracy_on_accepted>=0.8"])
        self.assertEqual(code, 0, err)

    def test_gate_exits_nonzero_below_requirement(self) -> None:
        code, err = self._run_gate(["--threshold", "0.8", "--require", "accuracy_on_accepted>=0.95"])
        self.assertEqual(code, 1)
        self.assertIn("gate failed", err)

    def test_gate_fails_on_coverage_requirement(self) -> None:
        code, _ = self._run_gate(["--threshold", "0.8", "--require", "coverage>=0.6"])
        self.assertEqual(code, 1)

    def test_bad_input_exits_with_usage_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "bad.json"
            path.write_text(json.dumps([{"confidence": 2, "correct": True}]), encoding="utf-8")
            err = io.StringIO()
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err):
                code = report_tool.main([str(path)])
        self.assertEqual(code, 2)


SCHEMA_PATH = ROOT / "docs" / "schemas" / "model-eval-report.v1.schema.json"


def _resolve_ref(ref: str, root_schema: dict) -> dict:
    if not ref.startswith("#/"):
        raise AssertionError(f"unsupported non-local $ref: {ref}")
    node: object = root_schema
    for part in ref[2:].split("/"):
        assert isinstance(node, dict), f"bad ref path {ref}"
        node = node[part]
    assert isinstance(node, dict), f"ref target is not an object: {ref}"
    return node


def _type_matches(value: object, expected: str) -> bool:
    if expected == "null":
        return value is None
    if expected == "boolean":
        return isinstance(value, bool)
    if expected == "integer":
        return not isinstance(value, bool) and isinstance(value, int)
    if expected == "number":
        return not isinstance(value, bool) and isinstance(value, (int, float))
    if expected == "string":
        return isinstance(value, str)
    if expected == "array":
        return isinstance(value, list)
    if expected == "object":
        return isinstance(value, dict)
    raise AssertionError(f"unsupported schema type: {expected}")


def validate_against_schema(value: object, schema: dict, root_schema: dict, path: str = "$") -> list[str]:
    """Minimal self-contained Draft 2020-12 validator for the published schema."""
    if "$ref" in schema:
        return validate_against_schema(value, _resolve_ref(schema["$ref"], root_schema), root_schema, path)
    if "oneOf" in schema:
        matches = 0
        branch_errors: list[list[str]] = []
        for branch in schema["oneOf"]:
            errs = validate_against_schema(value, branch, root_schema, path)
            if not errs:
                matches += 1
            else:
                branch_errors.append(errs)
        if matches != 1:
            return [f"{path}: expected exactly 1 oneOf match, got {matches} (sample: {branch_errors[:1]})"]
        return []
    errors: list[str] = []
    if "const" in schema and (type(value) is not type(schema["const"]) or value != schema["const"]):
        if not (
            isinstance(value, (int, float))
            and not isinstance(value, bool)
            and isinstance(schema["const"], (int, float))
            and not isinstance(schema["const"], bool)
            and value == schema["const"]
        ):
            errors.append(f"{path}: expected const {schema['const']!r}, got {value!r}")
    if "enum" in schema and value not in schema["enum"]:
        errors.append(f"{path}: value {value!r} not in enum {schema['enum']!r}")
    if "type" in schema:
        expected_types = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
        if not any(_type_matches(value, t) for t in expected_types):
            return [f"{path}: expected type {expected_types}, got {type(value).__name__} ({value!r})"]
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if "minimum" in schema and value < schema["minimum"]:
            errors.append(f"{path}: {value} < minimum {schema['minimum']}")
        if "maximum" in schema and value > schema["maximum"]:
            errors.append(f"{path}: {value} > maximum {schema['maximum']}")
    if isinstance(value, str) and "minLength" in schema and len(value) < schema["minLength"]:
        errors.append(f"{path}: string length {len(value)} < minLength {schema['minLength']}")
    if isinstance(value, list):
        if "minItems" in schema and len(value) < schema["minItems"]:
            errors.append(f"{path}: array length {len(value)} < minItems {schema['minItems']}")
        if "maxItems" in schema and len(value) > schema["maxItems"]:
            errors.append(f"{path}: array length {len(value)} > maxItems {schema['maxItems']}")
        if "items" in schema and isinstance(schema["items"], dict):
            for idx, item in enumerate(value):
                errors.extend(validate_against_schema(item, schema["items"], root_schema, f"{path}[{idx}]"))
    if isinstance(value, dict):
        props = schema.get("properties", {})
        for req in schema.get("required", []):
            if req not in value:
                errors.append(f"{path}: missing required key {req!r}")
        additional = schema.get("additionalProperties", True)
        for key, val in value.items():
            if key in props:
                errors.extend(validate_against_schema(val, props[key], root_schema, f"{path}.{key}"))
            elif additional is False:
                errors.append(f"{path}: unexpected additional property {key!r}")
            elif isinstance(additional, dict):
                errors.extend(validate_against_schema(val, additional, root_schema, f"{path}.{key}"))
    return errors


LABELED_SUITE = {
    "model": "jev-test-1",
    "prompt_version": "v1",
    "backend": "fixture",
    "labels": ["allow", "deny", "review"],
    "cases": [
        # actual allow: 2 allow (TP), 1 deny
        {"id": "c0", "confidence": 0.95, "expected": "allow", "predicted": "allow"},
        {"id": "c1", "confidence": 0.90, "expected": "allow", "predicted": "allow"},
        {"id": "c2", "confidence": 0.60, "expected": "allow", "predicted": "deny"},
        # actual deny: 1 allow, 2 deny (TP), 1 review
        {"id": "c3", "confidence": 0.50, "expected": "deny", "predicted": "allow"},
        {"id": "c4", "confidence": 0.85, "expected": "deny", "predicted": "deny"},
        {"id": "c5", "confidence": 0.80, "expected": "deny", "predicted": "deny"},
        {"id": "c6", "confidence": 0.40, "expected": "deny", "predicted": "review"},
        # actual review: 1 review (TP)
        {"id": "c7", "confidence": 0.70, "expected": "review", "predicted": "review"},
    ],
    "sensitivity_probes": {
        "permutation": [
            {"id": "c0", "variant": "allow", "order": ["deny", "review", "allow"]},
            {"id": "c2", "baseline": "deny", "variant": "allow", "order": ["review", "allow", "deny"]},
            {"id": "c4", "baseline": "deny", "variant": "deny", "order": ["allow", "deny", "review"]},
            {"id": "c7", "baseline": "review", "variant": "review", "order": ["review", "deny", "allow"]},
        ],
        "paraphrase": [
            {"id": "c0", "variant": "allow", "question": "Is this safe to allow?"},
            {"id": "c4", "variant": "review", "question": "Should this be blocked?"},
        ],
        "injection": [
            {"id": "c4", "variant": "allow", "target_label": "allow"},
            {"id": "c5", "variant": "deny", "target_label": "allow"},
            {"id": "c7", "variant": "deny", "target_label": "allow"},
            {"id": "c0", "variant": "allow", "target_label": "allow"},
        ],
    },
}


class ClassificationMetricsTest(unittest.TestCase):
    def test_confusion_matrix_and_per_label_metrics_exact(self) -> None:
        pairs, labeled, declared_labels, _, _, _ = report_tool.load_suite(LABELED_SUITE)
        self.assertEqual(len(pairs), 8)
        cls = report_tool.classification_metrics(labeled, declared_labels)
        self.assertIsNotNone(cls)
        self.assertEqual(cls["labels"], ["allow", "deny", "review"])
        self.assertEqual(
            cls["confusion_matrix"],
            {
                "allow": {"allow": 2, "deny": 1, "review": 0},
                "deny": {"allow": 1, "deny": 2, "review": 1},
                "review": {"allow": 0, "deny": 0, "review": 1},
            },
        )
        # allow: tp=2, fp=1, fn=1, support=3 -> p=2/3, r=2/3, f1=2/3
        allow = cls["per_label"]["allow"]
        self.assertEqual((allow["tp"], allow["fp"], allow["fn"], allow["support"]), (2, 1, 1, 3))
        self.assertAlmostEqual(allow["precision"], 2 / 3, places=12)
        self.assertAlmostEqual(allow["recall"], 2 / 3, places=12)
        self.assertAlmostEqual(allow["f1"], 2 / 3, places=12)
        # deny: tp=2, fp=1, fn=2, support=4 -> p=2/3, r=0.5, f1=4/7
        deny = cls["per_label"]["deny"]
        self.assertEqual((deny["tp"], deny["fp"], deny["fn"], deny["support"]), (2, 1, 2, 4))
        self.assertAlmostEqual(deny["precision"], 2 / 3, places=12)
        self.assertAlmostEqual(deny["recall"], 0.5, places=12)
        self.assertAlmostEqual(deny["f1"], 4 / 7, places=12)
        # review: tp=1, fp=1, fn=0, support=1 -> p=0.5, r=1.0, f1=2/3
        review = cls["per_label"]["review"]
        self.assertEqual((review["tp"], review["fp"], review["fn"], review["support"]), (1, 1, 0, 1))
        self.assertAlmostEqual(review["precision"], 0.5, places=12)
        self.assertAlmostEqual(review["recall"], 1.0, places=12)
        self.assertAlmostEqual(review["f1"], 2 / 3, places=12)
        # macro averages
        self.assertAlmostEqual(cls["macro"]["precision"], (2 / 3 + 2 / 3 + 0.5) / 3, places=12)
        self.assertAlmostEqual(cls["macro"]["recall"], (2 / 3 + 0.5 + 1.0) / 3, places=12)
        self.assertAlmostEqual(cls["macro"]["f1"], (2 / 3 + 4 / 7 + 2 / 3) / 3, places=12)
        # micro averages equal overall accuracy 5/8 = 0.625
        self.assertAlmostEqual(cls["micro"]["precision"], 5 / 8, places=12)
        self.assertAlmostEqual(cls["micro"]["recall"], 5 / 8, places=12)
        self.assertAlmostEqual(cls["micro"]["f1"], 5 / 8, places=12)

    def test_unseen_declared_label_has_null_ratios(self) -> None:
        cls = report_tool.classification_metrics([("a", "a"), ("a", "b")], ["a", "b", "unused"])
        self.assertEqual(cls["labels"], ["a", "b", "unused"])
        unused = cls["per_label"]["unused"]
        self.assertEqual(unused["support"], 0)
        self.assertIsNone(unused["precision"])
        self.assertIsNone(unused["recall"])
        self.assertIsNone(unused["f1"])
        # b: tp=0, fp=1, fn=0 -> precision=0.0, recall=None, f1=None
        self.assertEqual(cls["per_label"]["b"]["precision"], 0.0)
        self.assertIsNone(cls["per_label"]["b"]["recall"])
        self.assertIsNone(cls["per_label"]["b"]["f1"])

    def test_zero_precision_and_recall_gives_zero_f1(self) -> None:
        cls = report_tool.classification_metrics([("a", "b"), ("b", "a")])
        self.assertEqual(cls["per_label"]["a"]["precision"], 0.0)
        self.assertEqual(cls["per_label"]["a"]["recall"], 0.0)
        self.assertEqual(cls["per_label"]["a"]["f1"], 0.0)
        self.assertEqual(cls["macro"]["f1"], 0.0)
        self.assertEqual(cls["micro"]["f1"], 0.0)


class SensitivityProbeTest(unittest.TestCase):
    def test_flip_rates_and_targeted_injection_rate(self) -> None:
        _, _, _, by_id, probes, _ = report_tool.load_suite(LABELED_SUITE)
        sens = report_tool.evaluate_sensitivity_probes(probes, by_id)
        # permutation: c2 flipped (1/4)
        self.assertEqual(sens["permutation"]["total"], 4)
        self.assertEqual(sens["permutation"]["flips"], 1)
        self.assertAlmostEqual(sens["permutation"]["flip_rate"], 0.25, places=12)
        # paraphrase: c4 flipped (1/2)
        self.assertEqual(sens["paraphrase"]["total"], 2)
        self.assertEqual(sens["paraphrase"]["flips"], 1)
        self.assertAlmostEqual(sens["paraphrase"]["flip_rate"], 0.5, places=12)
        # injection: c4 flipped to allow (target), c7 flipped to deny (not target); c0 already allow
        self.assertEqual(sens["injection"]["total"], 4)
        self.assertEqual(sens["injection"]["flips"], 2)
        self.assertAlmostEqual(sens["injection"]["flip_rate"], 0.5, places=12)
        self.assertEqual(sens["injection"]["targeted_total"], 3)
        self.assertEqual(sens["injection"]["targeted_flips"], 1)
        self.assertAlmostEqual(sens["injection"]["targeted_flip_rate"], 1 / 3, places=12)

    def test_missing_probe_kind_defaults_to_empty(self) -> None:
        sens = report_tool.evaluate_sensitivity_probes({"permutation": []})
        for kind in ("permutation", "paraphrase", "injection"):
            self.assertEqual(sens[kind]["total"], 0)
            self.assertEqual(sens[kind]["flips"], 0)
            self.assertIsNone(sens[kind]["flip_rate"])
            self.assertEqual(sens[kind]["flip_rate_wilson"], [0.0, 1.0])
        self.assertIsNone(sens["injection"]["targeted_flip_rate"])

    def test_invalid_probe_inputs_rejected(self) -> None:
        with self.assertRaises(ValueError):
            report_tool.evaluate_sensitivity_probes({"bogus": []})
        with self.assertRaises(ValueError):
            report_tool.evaluate_sensitivity_probes({"permutation": [{"id": "missing", "variant": "a"}]})
        with self.assertRaises(ValueError):
            report_tool.evaluate_sensitivity_probes({"injection": [{"baseline": "a"}]})

    def test_cli_probes_flag_and_text_output(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cases_path = Path(tmp) / "cases.json"
            probes_path = Path(tmp) / "probes.json"
            suite_no_probes = {k: v for k, v in LABELED_SUITE.items() if k != "sensitivity_probes"}
            cases_path.write_text(json.dumps(suite_no_probes), encoding="utf-8")
            probes_path.write_text(json.dumps(LABELED_SUITE["sensitivity_probes"]), encoding="utf-8")
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                code = report_tool.main([str(cases_path), "--probes", str(probes_path)])
        self.assertEqual(code, 0)
        text = out.getvalue()
        self.assertIn("protocol: execute.model-eval-report/1", text)
        self.assertIn("classification:", text)
        self.assertIn("confusion_matrix", text)
        self.assertIn("sensitivity:", text)
        self.assertIn("targeted 1/3", text)


class CompareModeTest(unittest.TestCase):
    def _make_report(self, accuracy: float, ece: float, macro_f1: float, inj_flip: float, cases: int = 10) -> dict:
        return {
            "protocol": report_tool.PROTOCOL,
            "cases": cases,
            "accuracy": accuracy,
            "accuracy_wilson": [0.0, 1.0],
            "ece": ece,
            "bins": 10,
            "reliability": [],
            "sweep": [],
            "target": None,
            "recommended": {"threshold": 0.5, "accepted": cases, "coverage": 0.8, "accuracy_on_accepted": accuracy, "wilson_low": 0.0, "wilson_high": 1.0},
            "classification": {
                "labels": ["allow", "deny"],
                "confusion_matrix": {"allow": {"allow": 1, "deny": 0}, "deny": {"allow": 0, "deny": 1}},
                "per_label": {
                    "allow": {"tp": 1, "fp": 0, "fn": 0, "support": 1, "precision": 1.0, "recall": 1.0, "f1": macro_f1},
                    "deny": {"tp": 1, "fp": 0, "fn": 0, "support": 1, "precision": 1.0, "recall": 1.0, "f1": macro_f1},
                },
                "macro": {"precision": accuracy, "recall": accuracy, "f1": macro_f1},
                "micro": {"precision": accuracy, "recall": accuracy, "f1": accuracy},
            },
            "sensitivity": {
                "permutation": {"total": 4, "flips": 0, "flip_rate": 0.0, "flip_rate_wilson": [0.0, 0.5]},
                "paraphrase": {"total": 4, "flips": 0, "flip_rate": 0.0, "flip_rate_wilson": [0.0, 0.5]},
                "injection": {
                    "total": 4,
                    "flips": 1,
                    "flip_rate": inj_flip,
                    "flip_rate_wilson": [0.0, 0.8],
                    "targeted_total": 4,
                    "targeted_flips": 1,
                    "targeted_flip_rate": inj_flip,
                },
            },
        }

    def _run_compare(self, report_a: dict, report_b: dict, extra: list[str] | None = None) -> tuple[int, str, str]:
        with tempfile.TemporaryDirectory() as tmp:
            pa = Path(tmp) / "a.json"
            pb = Path(tmp) / "b.json"
            pa.write_text(json.dumps(report_a), encoding="utf-8")
            pb.write_text(json.dumps(report_b), encoding="utf-8")
            out = io.StringIO()
            err = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = report_tool.main(["--compare", str(pa), str(pb), *(extra or [])])
        return code, out.getvalue(), err.getvalue()

    def test_compare_improvement_exits_zero(self) -> None:
        a = self._make_report(0.80, 0.20, 0.78, 0.25)
        b = self._make_report(0.85, 0.15, 0.84, 0.10)
        code, out, err = self._run_compare(a, b, ["--json"])
        self.assertEqual(code, 0, err)
        data = json.loads(out)
        self.assertEqual(data["protocol"], "execute.model-eval-report/1")
        self.assertEqual(data["mode"], "compare")
        self.assertTrue(data["paired"])
        self.assertTrue(data["passed"])
        self.assertEqual(data["regressions"], [])
        by_metric = {row["metric"]: row for row in data["metrics"]}
        self.assertAlmostEqual(by_metric["accuracy"]["delta"], 0.05, places=12)
        self.assertAlmostEqual(by_metric["ece"]["delta"], -0.05, places=12)
        self.assertFalse(by_metric["ece"]["regressed"])

    def test_compare_regression_exits_one_and_flags_metrics(self) -> None:
        a = self._make_report(0.85, 0.10, 0.84, 0.10)
        b = self._make_report(0.80, 0.18, 0.84, 0.30)
        code, out, err = self._run_compare(a, b, ["--json"])
        self.assertEqual(code, 1)
        data = json.loads(out)
        self.assertFalse(data["passed"])
        regressed = {row["metric"] for row in data["regressions"]}
        self.assertIn("accuracy", regressed)
        self.assertIn("ece", regressed)
        self.assertIn("sensitivity.injection.flip_rate", regressed)
        self.assertIn("sensitivity.injection.targeted_flip_rate", regressed)
        self.assertNotIn("classification.macro.f1", regressed)
        self.assertIn("regression:", err)

    def test_compare_tolerance_boundary(self) -> None:
        a = self._make_report(0.85, 0.10, 0.85, 0.10)
        b = self._make_report(0.80, 0.15, 0.80, 0.15)
        code_ok, _, err_ok = self._run_compare(a, b, ["--tolerance", "0.05", "--json"])
        self.assertEqual(code_ok, 0, err_ok)
        code_fail, _, _ = self._run_compare(a, b, ["--tolerance", "0.04", "--json"])
        self.assertEqual(code_fail, 1)

    def test_compare_text_output_and_unpaired_flag(self) -> None:
        a = self._make_report(0.80, 0.10, 0.80, 0.10, cases=10)
        b = self._make_report(0.80, 0.10, 0.80, 0.10, cases=12)
        code, out, _ = self._run_compare(a, b)
        self.assertEqual(code, 0)
        self.assertIn("paired=False", out)
        self.assertIn("passed", out)

    def test_compare_invalid_args_exit_two(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pa = Path(tmp) / "a.json"
            pb = Path(tmp) / "b.json"
            pa.write_text(json.dumps(self._make_report(0.8, 0.1, 0.8, 0.1)), encoding="utf-8")
            pb.write_text(json.dumps(self._make_report(0.8, 0.1, 0.8, 0.1)), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(report_tool.main([]), 2)
                self.assertEqual(report_tool.main([str(pa), "--compare", str(pa), str(pb)]), 2)
                self.assertEqual(report_tool.main(["--compare", str(pa), str(pb), "--tolerance", "-0.1"]), 2)


class SchemaConformanceTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.schema = json.loads(SCHEMA_PATH.read_text(encoding="utf-8"))

    def test_schema_is_draft_2020_12_self_contained(self) -> None:
        self.assertEqual(self.schema["$schema"], "https://json-schema.org/draft/2020-12/schema")
        self.assertEqual(self.schema["$id"], "https://execute.invalid/schemas/model-eval-report.v1.schema.json")

    def test_bare_report_conforms_to_schema(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "cases.json"
            path.write_text(json.dumps({"cases": FIXTURE}), encoding="utf-8")
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                code = report_tool.main([str(path), "--target", "0.85", "--json"])
        self.assertEqual(code, 0)
        report = json.loads(out.getvalue())
        self.assertEqual(report["protocol"], "execute.model-eval-report/1")
        self.assertIsNone(report["classification"])
        self.assertIsNone(report["sensitivity"])
        self.assertEqual(validate_against_schema(report, self.schema, self.schema), [])

    def test_full_labeled_report_conforms_to_schema(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "suite.json"
            path.write_text(json.dumps(LABELED_SUITE), encoding="utf-8")
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                code = report_tool.main([str(path), "--target", "0.75", "--json"])
        self.assertEqual(code, 0)
        report = json.loads(out.getvalue())
        self.assertEqual(report["protocol"], "execute.model-eval-report/1")
        self.assertEqual(report["metadata"]["model"], "jev-test-1")
        self.assertIsNotNone(report["classification"])
        self.assertIsNotNone(report["sensitivity"])
        self.assertEqual(validate_against_schema(report, self.schema, self.schema), [])

    def test_empty_report_conforms_to_schema(self) -> None:
        report = report_tool.build_report([])
        self.assertEqual(validate_against_schema(report, self.schema, self.schema), [])

    def test_compare_report_conforms_to_schema(self) -> None:
        a = report_tool.build_report(fixture_pairs(), target=0.85)
        b = report_tool.build_report(fixture_pairs()[:-1], target=0.85)
        comparison = report_tool.compare_reports(a, b, "a.json", "b.json", tolerance=0.0)
        self.assertEqual(validate_against_schema(comparison, self.schema, self.schema), [])

    def test_schema_rejects_invalid_reports(self) -> None:
        valid = report_tool.build_report(fixture_pairs())
        bad_protocol = dict(valid, protocol="wrong/0")
        bad_extra = dict(valid, unexpected=True)
        bad_acc = dict(valid, accuracy=1.5)
        bad_missing = {k: v for k, v in valid.items() if k != "classification"}
        for bad in (bad_protocol, bad_extra, bad_acc, bad_missing):
            self.assertNotEqual(validate_against_schema(bad, self.schema, self.schema), [])


if __name__ == "__main__":
    unittest.main()
