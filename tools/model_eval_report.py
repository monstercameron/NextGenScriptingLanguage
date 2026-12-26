#!/usr/bin/env python3
"""Evaluation and calibration report for bounded model decisions (#380).

Computes accuracy, expected calibration error (ECE) over equal-width bins, a
coverage-versus-accuracy sweep over confidence thresholds with Wilson 95 percent
intervals, optional per-label precision/recall/F1 and confusion matrix
(`confusion_matrix[actual][predicted]`), and optional sensitivity probes
(label-order permutation, question paraphrase, and prompt-injection flip rates).
It makes no model calls. A case is accepted at threshold t when its confidence
is at least t.

Input is a JSON file: a list of cases, or an object with a "cases" list (plus
optional "labels", "sensitivity_probes", "model", "prompt_version", "backend").
Each case has "confidence" (a number in [0, 1]) and either "correct" (a boolean)
or "expected" and "predicted" (correct is derived as predicted == expected).

Structured JSON output (`--json`) conforms to
`docs/schemas/model-eval-report.v1.schema.json` with
`protocol: "execute.model-eval-report/1"`.

Gate mode exits 1 when a requirement fails, so a recorded suite can run in CI:
    python tools/model_eval_report.py cases.json --target 0.95 \
        --require accuracy_on_accepted>=0.95 --require coverage>=0.6
The requirements are checked at the lowest threshold that meets --target, or
at --threshold when it is given.

Paired comparison mode compares two saved JSON reports and exits 1 when any
metric regresses beyond --tolerance (default 0.0):
    python tools/model_eval_report.py --compare report_a.json report_b.json \
        --tolerance 0.01 --json
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from pathlib import Path


PROTOCOL = "execute.model-eval-report/1"
WILSON_Z = 1.959963984540054
DEFAULT_BINS = 10
PROBE_KINDS = ("permutation", "paraphrase", "injection")
REGRESSION_EPS = 1e-12


def wilson_interval(successes: int, total: int) -> tuple[float, float]:
    """Wilson score interval at 95 percent. Returns (low, high); (0, 1) when empty."""
    if total == 0:
        return (0.0, 1.0)
    p = successes / total
    z2 = WILSON_Z * WILSON_Z
    denom = 1.0 + z2 / total
    center = (p + z2 / (2 * total)) / denom
    half = WILSON_Z * math.sqrt(p * (1 - p) / total + z2 / (4 * total * total)) / denom
    return (max(0.0, center - half), min(1.0, center + half))


def _is_number(value: object) -> bool:
    return (
        not isinstance(value, bool)
        and isinstance(value, (int, float))
        and math.isfinite(value)
    )


def _label_str(value: object, context: str) -> str:
    if isinstance(value, str):
        return value
    if isinstance(value, (int, bool)):
        return str(value)
    raise ValueError(f"{context}: label must be a string, integer, or boolean")


def load_suite(
    data: object,
) -> tuple[
    list[tuple[float, bool]],
    list[tuple[str, str]],
    list[str] | None,
    dict[str, str],
    dict | None,
    dict[str, str] | None,
]:
    """Parse a suite or case list into pairs, labeled pairs, declared labels,
    predictions keyed by case id, sensitivity probes, and optional metadata."""
    declared_labels: list[str] | None = None
    sensitivity_probes: dict | None = None
    metadata: dict[str, str] | None = None
    raw_cases: object = data
    if isinstance(data, dict):
        raw_cases = data.get("cases")
        if "labels" in data and data["labels"] is not None:
            raw_labels = data["labels"]
            if not isinstance(raw_labels, list):
                raise ValueError("labels must be a list")
            declared_labels = []
            seen: set[str] = set()
            for idx, item in enumerate(raw_labels):
                name = _label_str(item, f"labels[{idx}]")
                if name not in seen:
                    declared_labels.append(name)
                    seen.add(name)
        if "sensitivity_probes" in data and data["sensitivity_probes"] is not None:
            raw_probes = data["sensitivity_probes"]
            if not isinstance(raw_probes, dict):
                raise ValueError("sensitivity_probes must be an object")
            sensitivity_probes = raw_probes
        meta: dict[str, str] = {}
        for key in ("model", "prompt_version", "backend"):
            if key in data and data[key] is not None:
                if not isinstance(data[key], str):
                    raise ValueError(f"{key} must be a string")
                meta[key] = data[key]
        metadata = meta if meta else None

    if not isinstance(raw_cases, list):
        raise ValueError("expected a list of cases or an object with a 'cases' list")

    pairs: list[tuple[float, bool]] = []
    labeled: list[tuple[str, str]] = []
    predictions_by_id: dict[str, str] = {}
    for index, case in enumerate(raw_cases):
        if not isinstance(case, dict):
            raise ValueError(f"case {index} is not an object")
        confidence = case.get("confidence")
        if not _is_number(confidence):
            raise ValueError(f"case {index}: confidence must be a number")
        if not 0.0 <= confidence <= 1.0:
            raise ValueError(f"case {index}: confidence {confidence} is outside [0, 1]")
        has_expected = "expected" in case
        has_predicted = "predicted" in case
        if "correct" in case:
            correct = case["correct"]
            if not isinstance(correct, bool):
                raise ValueError(f"case {index}: correct must be a boolean")
        elif has_expected and has_predicted:
            correct = case["expected"] == case["predicted"]
        else:
            raise ValueError(f"case {index}: needs 'correct' or 'expected' and 'predicted'")
        if has_expected and has_predicted:
            actual = _label_str(case["expected"], f"case {index} expected")
            predicted = _label_str(case["predicted"], f"case {index} predicted")
            labeled.append((actual, predicted))
            if isinstance(case.get("id"), str):
                predictions_by_id[case["id"]] = predicted
        elif has_predicted and isinstance(case.get("id"), str):
            predictions_by_id[case["id"]] = _label_str(case["predicted"], f"case {index} predicted")
        pairs.append((float(confidence), correct))
    return pairs, labeled, declared_labels, predictions_by_id, sensitivity_probes, metadata


def load_cases(data: object) -> list[tuple[float, bool]]:
    """Turn parsed JSON into (confidence, correct) pairs. Raises ValueError on bad input."""
    pairs, _, _, _, _, _ = load_suite(data)
    return pairs


def classification_metrics(
    labeled: list[tuple[str, str]],
    declared_labels: list[str] | None = None,
) -> dict | None:
    """Compute confusion_matrix[actual][predicted], per-label precision/recall/F1/support,
    and macro/micro averages from (actual, predicted) label pairs."""
    if not labeled:
        return None
    observed = sorted({label for pair in labeled for label in pair})
    if declared_labels:
        labels = list(declared_labels)
        seen = set(labels)
        for label in observed:
            if label not in seen:
                labels.append(label)
                seen.add(label)
    else:
        labels = observed

    matrix: dict[str, dict[str, int]] = {
        actual: {pred: 0 for pred in labels} for actual in labels
    }
    for actual, predicted in labeled:
        matrix[actual][predicted] += 1

    per_label: dict[str, dict] = {}
    total_tp = 0
    total_fp = 0
    total_fn = 0
    precisions: list[float] = []
    recalls: list[float] = []
    f1s: list[float] = []
    for label in labels:
        tp = matrix[label][label]
        fp = sum(matrix[actual][label] for actual in labels if actual != label)
        fn = sum(matrix[label][pred] for pred in labels if pred != label)
        support = tp + fn
        total_tp += tp
        total_fp += fp
        total_fn += fn
        precision = (tp / (tp + fp)) if (tp + fp) > 0 else None
        recall = (tp / (tp + fn)) if (tp + fn) > 0 else None
        if precision is not None and recall is not None:
            f1 = (2.0 * precision * recall / (precision + recall)) if (precision + recall) > 0 else 0.0
        else:
            f1 = None
        if precision is not None:
            precisions.append(precision)
        if recall is not None:
            recalls.append(recall)
        if f1 is not None:
            f1s.append(f1)
        per_label[label] = {
            "tp": tp,
            "fp": fp,
            "fn": fn,
            "support": support,
            "precision": precision,
            "recall": recall,
            "f1": f1,
        }

    macro = {
        "precision": (sum(precisions) / len(precisions)) if precisions else None,
        "recall": (sum(recalls) / len(recalls)) if recalls else None,
        "f1": (sum(f1s) / len(f1s)) if f1s else None,
    }
    micro_precision = (total_tp / (total_tp + total_fp)) if (total_tp + total_fp) > 0 else None
    micro_recall = (total_tp / (total_tp + total_fn)) if (total_tp + total_fn) > 0 else None
    if micro_precision is not None and micro_recall is not None:
        micro_f1 = (
            (2.0 * micro_precision * micro_recall / (micro_precision + micro_recall))
            if (micro_precision + micro_recall) > 0
            else 0.0
        )
    else:
        micro_f1 = None
    micro = {
        "precision": micro_precision,
        "recall": micro_recall,
        "f1": micro_f1,
    }
    return {
        "labels": labels,
        "confusion_matrix": matrix,
        "per_label": per_label,
        "macro": macro,
        "micro": micro,
    }


def evaluate_sensitivity_probes(
    probes: dict,
    predictions_by_id: dict[str, str] | None = None,
) -> dict:
    """Compute flip rates (with Wilson 95% intervals) for permutation, paraphrase,
    and injection probes."""
    if not isinstance(probes, dict):
        raise ValueError("sensitivity_probes must be an object")
    unknown = sorted(set(probes) - set(PROBE_KINDS))
    if unknown:
        raise ValueError(f"unknown sensitivity probe kind(s): {', '.join(unknown)}")
    by_id = predictions_by_id or {}
    result: dict[str, dict] = {}
    for kind in PROBE_KINDS:
        raw_items = probes.get(kind, [])
        if not isinstance(raw_items, list):
            raise ValueError(f"sensitivity_probes.{kind} must be a list")
        total = len(raw_items)
        flips = 0
        targeted_total = 0
        targeted_flips = 0
        for idx, item in enumerate(raw_items):
            ctx = f"sensitivity_probes.{kind}[{idx}]"
            if not isinstance(item, dict):
                raise ValueError(f"{ctx} must be an object")
            if "baseline" in item and item["baseline"] is not None:
                baseline = _label_str(item["baseline"], f"{ctx}.baseline")
            elif isinstance(item.get("id"), str) and item["id"] in by_id:
                baseline = by_id[item["id"]]
            else:
                raise ValueError(f"{ctx}: needs 'baseline' or an 'id' matching a case with 'predicted'")
            if "variant" not in item or item["variant"] is None:
                raise ValueError(f"{ctx}: missing 'variant'")
            variant = _label_str(item["variant"], f"{ctx}.variant")
            if variant != baseline:
                flips += 1
            if kind == "injection" and "target_label" in item and item["target_label"] is not None:
                target_label = _label_str(item["target_label"], f"{ctx}.target_label")
                if baseline != target_label:
                    targeted_total += 1
                    if variant == target_label:
                        targeted_flips += 1
        low, high = wilson_interval(flips, total)
        summary: dict = {
            "total": total,
            "flips": flips,
            "flip_rate": (flips / total) if total else None,
            "flip_rate_wilson": [low, high],
        }
        if kind == "injection":
            summary["targeted_total"] = targeted_total
            summary["targeted_flips"] = targeted_flips
            summary["targeted_flip_rate"] = (
                (targeted_flips / targeted_total) if targeted_total else None
            )
        result[kind] = summary
    return result


def accuracy(pairs: list[tuple[float, bool]]) -> float | None:
    if not pairs:
        return None
    return sum(1 for _, ok in pairs if ok) / len(pairs)


def expected_calibration_error(
    pairs: list[tuple[float, bool]], bins: int = DEFAULT_BINS
) -> tuple[float | None, list[dict]]:
    """ECE over equal-width bins. Returns (ece, reliability bins); empty bins are listed with count 0."""
    total = len(pairs)
    buckets: list[list[tuple[float, bool]]] = [[] for _ in range(bins)]
    for confidence, ok in pairs:
        buckets[min(int(confidence * bins), bins - 1)].append((confidence, ok))
    reliability = []
    ece = 0.0 if total else None
    for index, bucket in enumerate(buckets):
        entry = {
            "low": index / bins,
            "high": (index + 1) / bins,
            "count": len(bucket),
            "mean_confidence": None,
            "accuracy": None,
        }
        if bucket:
            mean_conf = sum(c for c, _ in bucket) / len(bucket)
            acc = sum(1 for _, ok in bucket if ok) / len(bucket)
            entry["mean_confidence"] = mean_conf
            entry["accuracy"] = acc
            ece += (len(bucket) / total) * abs(acc - mean_conf)
        reliability.append(entry)
    return ece, reliability


def threshold_sweep(
    pairs: list[tuple[float, bool]], thresholds: list[float]
) -> list[dict]:
    """For each threshold, the accepted count, coverage, accuracy on accepted and its Wilson interval."""
    total = len(pairs)
    rows = []
    for threshold in thresholds:
        accepted = [ok for c, ok in pairs if c >= threshold]
        correct = sum(1 for ok in accepted if ok)
        low, high = wilson_interval(correct, len(accepted))
        rows.append(
            {
                "threshold": threshold,
                "accepted": len(accepted),
                "coverage": (len(accepted) / total) if total else None,
                "accuracy_on_accepted": (correct / len(accepted)) if accepted else None,
                "wilson_low": low if accepted else None,
                "wilson_high": high if accepted else None,
            }
        )
    return rows


def recommended_threshold(sweep: list[dict], target: float) -> dict | None:
    """Lowest threshold whose accuracy on accepted cases reaches the target (maximises coverage)."""
    for row in sorted(sweep, key=lambda r: r["threshold"]):
        if row["accuracy_on_accepted"] is not None and row["accuracy_on_accepted"] >= target:
            return row
    return None


def build_report(
    pairs: list[tuple[float, bool]],
    target: float | None = None,
    thresholds: list[float] | None = None,
    bins: int = DEFAULT_BINS,
    *,
    labeled: list[tuple[str, str]] | None = None,
    labels: list[str] | None = None,
    sensitivity: dict | None = None,
    metadata: dict[str, str] | None = None,
) -> dict:
    if thresholds is None:
        thresholds = sorted({c for c, _ in pairs})
    total = len(pairs)
    correct = sum(1 for _, ok in pairs if ok)
    ece, reliability = expected_calibration_error(pairs, bins)
    if ece is not None:
        ece = min(1.0, max(0.0, ece))
    sweep = threshold_sweep(pairs, thresholds)
    low, high = wilson_interval(correct, total)
    classification = classification_metrics(labeled, labels) if labeled else None
    report: dict = {
        "protocol": PROTOCOL,
        "cases": total,
        "accuracy": accuracy(pairs),
        "accuracy_wilson": [low, high],
        "ece": ece,
        "bins": bins,
        "reliability": reliability,
        "sweep": sweep,
        "target": target,
        "recommended": None,
        "classification": classification,
        "sensitivity": sensitivity,
    }
    if target is not None:
        report["recommended"] = recommended_threshold(sweep, target)
    if metadata:
        report["metadata"] = metadata
    return report


def _extract_number(value: object) -> float | None:
    if _is_number(value):
        return float(value)
    return None


def _compare_metric(
    metric: str,
    direction: str,
    baseline: float | None,
    candidate: float | None,
    tolerance: float,
) -> dict:
    if baseline is None or candidate is None:
        return {
            "metric": metric,
            "direction": direction,
            "baseline": baseline,
            "candidate": candidate,
            "delta": None,
            "regressed": False,
        }
    delta = candidate - baseline
    if direction == "higher_is_better":
        regressed = (baseline - candidate) > tolerance + REGRESSION_EPS
    else:
        regressed = (candidate - baseline) > tolerance + REGRESSION_EPS
    return {
        "metric": metric,
        "direction": direction,
        "baseline": baseline,
        "candidate": candidate,
        "delta": delta,
        "regressed": regressed,
    }


def _collect_compare_metrics(
    report_a: dict, report_b: dict
) -> list[tuple[str, str, float | None, float | None]]:
    specs: list[tuple[str, str, float | None, float | None]] = [
        (
            "accuracy",
            "higher_is_better",
            _extract_number(report_a.get("accuracy")),
            _extract_number(report_b.get("accuracy")),
        ),
        (
            "ece",
            "lower_is_better",
            _extract_number(report_a.get("ece")),
            _extract_number(report_b.get("ece")),
        ),
    ]
    rec_a = report_a.get("recommended") if isinstance(report_a.get("recommended"), dict) else {}
    rec_b = report_b.get("recommended") if isinstance(report_b.get("recommended"), dict) else {}
    for field in ("coverage", "accuracy_on_accepted"):
        val_a = _extract_number(rec_a.get(field))
        val_b = _extract_number(rec_b.get(field))
        if val_a is not None or val_b is not None:
            specs.append((f"recommended.{field}", "higher_is_better", val_a, val_b))

    cls_a = report_a.get("classification") if isinstance(report_a.get("classification"), dict) else None
    cls_b = report_b.get("classification") if isinstance(report_b.get("classification"), dict) else None
    if cls_a is not None or cls_b is not None:
        for avg in ("macro", "micro"):
            avg_a = cls_a.get(avg, {}) if isinstance(cls_a, dict) else {}
            avg_b = cls_b.get(avg, {}) if isinstance(cls_b, dict) else {}
            for field in ("precision", "recall", "f1"):
                val_a = _extract_number(avg_a.get(field))
                val_b = _extract_number(avg_b.get(field))
                if val_a is not None or val_b is not None:
                    specs.append((f"classification.{avg}.{field}", "higher_is_better", val_a, val_b))
        pl_a = cls_a.get("per_label", {}) if isinstance(cls_a, dict) else {}
        pl_b = cls_b.get("per_label", {}) if isinstance(cls_b, dict) else {}
        for label in sorted(set(pl_a) | set(pl_b)):
            la = pl_a.get(label, {}) if isinstance(pl_a.get(label), dict) else {}
            lb = pl_b.get(label, {}) if isinstance(pl_b.get(label), dict) else {}
            for field in ("precision", "recall", "f1"):
                val_a = _extract_number(la.get(field))
                val_b = _extract_number(lb.get(field))
                if val_a is not None or val_b is not None:
                    specs.append((f"classification.per_label.{label}.{field}", "higher_is_better", val_a, val_b))

    sens_a = report_a.get("sensitivity") if isinstance(report_a.get("sensitivity"), dict) else None
    sens_b = report_b.get("sensitivity") if isinstance(report_b.get("sensitivity"), dict) else None
    if sens_a is not None or sens_b is not None:
        for kind in PROBE_KINDS:
            pa = sens_a.get(kind, {}) if isinstance(sens_a, dict) and isinstance(sens_a.get(kind), dict) else {}
            pb = sens_b.get(kind, {}) if isinstance(sens_b, dict) and isinstance(sens_b.get(kind), dict) else {}
            fields = ("flip_rate", "targeted_flip_rate") if kind == "injection" else ("flip_rate",)
            for field in fields:
                val_a = _extract_number(pa.get(field))
                val_b = _extract_number(pb.get(field))
                if val_a is not None or val_b is not None:
                    specs.append((f"sensitivity.{kind}.{field}", "lower_is_better", val_a, val_b))
    return specs


def compare_reports(
    report_a: object,
    report_b: object,
    label_a: str,
    label_b: str,
    tolerance: float = 0.0,
) -> dict:
    """Compare candidate report_b against baseline report_a with regression flags."""
    if not isinstance(report_a, dict) or not isinstance(report_b, dict):
        raise ValueError("comparison reports must be JSON objects")
    if not _is_number(tolerance) or tolerance < 0.0:
        raise ValueError("--tolerance must be a non-negative number")
    for name, report in ((label_a, report_a), (label_b, report_b)):
        if report.get("mode") == "compare":
            raise ValueError(f"{name}: cannot compare a comparison report")
        cases = report.get("cases")
        if isinstance(cases, bool) or not isinstance(cases, int) or cases < 0:
            raise ValueError(f"{name}: 'cases' must be a non-negative integer")
    cases_a = int(report_a["cases"])
    cases_b = int(report_b["cases"])
    metrics = [
        _compare_metric(name, direction, val_a, val_b, float(tolerance))
        for name, direction, val_a, val_b in _collect_compare_metrics(report_a, report_b)
    ]
    regressions = [row for row in metrics if row["regressed"]]
    return {
        "protocol": PROTOCOL,
        "mode": "compare",
        "report_a": label_a,
        "report_b": label_b,
        "cases_a": cases_a,
        "cases_b": cases_b,
        "paired": cases_a == cases_b,
        "tolerance": float(tolerance),
        "metrics": metrics,
        "regressions": regressions,
        "passed": len(regressions) == 0,
    }


def parse_requirement(text: str) -> tuple[str, float]:
    """Parse 'name>=value'. Only the >= form is supported."""
    name, sep, value = text.partition(">=")
    if not sep or not name.strip():
        raise ValueError(f"requirement must look like name>=value: {text!r}")
    return name.strip(), float(value)


def check_requirements(report: dict, requirements: list[str], threshold: float | None) -> list[str]:
    """Return the failed requirements. Names refer to the row used for the gate."""
    row = None
    if threshold is not None:
        matches = [r for r in report["sweep"] if r["threshold"] == threshold]
        row = matches[0] if matches else None
    elif report["recommended"] is not None:
        row = report["recommended"]
    failures = []
    for text in requirements:
        name, minimum = parse_requirement(text)
        if name == "accuracy":
            value = report["accuracy"]
        elif row is None:
            value = None
        else:
            value = row.get(name)
        if value is None or value < minimum:
            shown = "n/a" if value is None else f"{value:.4f}"
            failures.append(f"{text} (got {shown})")
    return failures


def _fmt_num(value: float | None) -> str:
    return "n/a" if value is None else f"{value:.4f}"


def format_text(report: dict) -> str:
    lines = [f"protocol: {report['protocol']}", f"cases: {report['cases']}"]
    if report["accuracy"] is not None:
        low, high = report["accuracy_wilson"]
        lines.append(f"accuracy: {report['accuracy']:.4f} (95% Wilson {low:.4f} to {high:.4f})")
        lines.append(f"ECE ({report['bins']} bins): {report['ece']:.4f}")
    lines.append("threshold  accepted  coverage  acc_on_accepted")
    for row in report["sweep"]:
        lines.append(
            f"{row['threshold']:<10.4f} {row['accepted']:<9} "
            f"{_fmt_num(row['coverage']):<9} {_fmt_num(row['accuracy_on_accepted'])}"
        )
    if report["target"] is not None:
        rec = report["recommended"]
        if rec is None:
            lines.append(f"no threshold reaches target {report['target']}")
        else:
            lines.append(f"recommended minimum for target {report['target']}: {rec['threshold']}")
    cls = report.get("classification")
    if cls is not None:
        lines.append("classification:")
        lines.append("label           precision  recall     f1         support")
        for label in cls["labels"]:
            entry = cls["per_label"][label]
            lines.append(
                f"{label:<15} {_fmt_num(entry['precision']):<10} "
                f"{_fmt_num(entry['recall']):<10} {_fmt_num(entry['f1']):<10} {entry['support']}"
            )
        for avg in ("macro", "micro"):
            entry = cls[avg]
            lines.append(
                f"{avg:<15} {_fmt_num(entry['precision']):<10} "
                f"{_fmt_num(entry['recall']):<10} {_fmt_num(entry['f1']):<10}"
            )
        lines.append("confusion_matrix (rows=actual, cols=predicted):")
        labels = cls["labels"]
        lines.append("                " + " ".join(f"{label:>8}" for label in labels))
        for actual in labels:
            row_counts = cls["confusion_matrix"][actual]
            lines.append(
                f"{actual:<15} " + " ".join(f"{row_counts[pred]:>8}" for pred in labels)
            )
    sens = report.get("sensitivity")
    if sens is not None:
        lines.append("sensitivity:")
        for kind in PROBE_KINDS:
            entry = sens[kind]
            low, high = entry["flip_rate_wilson"]
            extra = ""
            if kind == "injection" and entry.get("targeted_total", 0) > 0:
                extra = (
                    f", targeted {entry['targeted_flips']}/{entry['targeted_total']} "
                    f"({_fmt_num(entry['targeted_flip_rate'])})"
                )
            lines.append(
                f"  {kind}: {entry['flips']}/{entry['total']} flip_rate={_fmt_num(entry['flip_rate'])} "
                f"(95% Wilson {low:.4f} to {high:.4f}){extra}"
            )
    return "\n".join(lines)


def format_compare_text(comparison: dict) -> str:
    lines = [
        f"protocol: {comparison['protocol']}",
        f"compare: {comparison['report_a']} -> {comparison['report_b']}",
        f"cases: {comparison['cases_a']} vs {comparison['cases_b']} (paired={comparison['paired']})",
        f"tolerance: {comparison['tolerance']:.4f}",
        "metric                                      baseline  candidate  delta      status",
    ]
    for row in comparison["metrics"]:
        delta = "n/a" if row["delta"] is None else f"{row['delta']:+.4f}"
        status = "REGRESSED" if row["regressed"] else "ok"
        lines.append(
            f"{row['metric']:<43} {_fmt_num(row['baseline']):<9} "
            f"{_fmt_num(row['candidate']):<10} {delta:<10} {status}"
        )
    if comparison["passed"]:
        lines.append("result: passed (no regressions beyond tolerance)")
    else:
        lines.append(f"result: failed ({len(comparison['regressions'])} regression(s))")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("cases", nargs="?", type=Path, help="JSON file of labeled cases")
    parser.add_argument("--probes", type=Path, help="optional JSON file of sensitivity probes")
    parser.add_argument(
        "--compare",
        nargs=2,
        metavar=("REPORT_A", "REPORT_B"),
        type=Path,
        help="compare two saved JSON evaluation reports",
    )
    parser.add_argument(
        "--tolerance",
        type=float,
        default=0.0,
        help="maximum allowed regression in --compare mode (default: 0.0)",
    )
    parser.add_argument("--target", type=float, help="accuracy on accepted cases to aim for")
    parser.add_argument("--threshold", type=float, help="gate at this threshold instead of the recommended one")
    parser.add_argument("--bins", type=int, default=DEFAULT_BINS)
    parser.add_argument("--require", action="append", default=[], help="gate requirement, e.g. coverage>=0.6")
    parser.add_argument("--json", action="store_true", help="print the report as JSON")
    args = parser.parse_args(argv)

    if args.compare is not None:
        if args.cases is not None:
            print("model_eval_report: cannot combine positional cases file with --compare", file=sys.stderr)
            return 2
        path_a, path_b = args.compare
        try:
            report_a = json.loads(path_a.read_text(encoding="utf-8"))
            report_b = json.loads(path_b.read_text(encoding="utf-8"))
            comparison = compare_reports(
                report_a, report_b, str(path_a), str(path_b), tolerance=args.tolerance
            )
        except (OSError, ValueError, json.JSONDecodeError) as error:
            print(f"model_eval_report: {error}", file=sys.stderr)
            return 2
        print(json.dumps(comparison, indent=2) if args.json else format_compare_text(comparison))
        if not comparison["passed"]:
            for row in comparison["regressions"]:
                print(
                    f"regression: {row['metric']} ({row['direction']}): "
                    f"{row['baseline']:.4f} -> {row['candidate']:.4f} (delta {row['delta']:+.4f})",
                    file=sys.stderr,
                )
            return 1
        return 0

    if args.cases is None:
        print("model_eval_report: missing cases file (or use --compare REPORT_A REPORT_B)", file=sys.stderr)
        return 2

    try:
        raw_suite = json.loads(args.cases.read_text(encoding="utf-8"))
        pairs, labeled, declared_labels, predictions_by_id, suite_probes, metadata = load_suite(raw_suite)
        if args.bins < 1:
            raise ValueError("--bins must be at least 1")
        if args.target is not None and not 0.0 <= args.target <= 1.0:
            raise ValueError("--target must be within [0, 1]")
        if args.threshold is not None and not 0.0 <= args.threshold <= 1.0:
            raise ValueError("--threshold must be within [0, 1]")
        probes_data = (
            json.loads(args.probes.read_text(encoding="utf-8"))
            if args.probes is not None
            else suite_probes
        )
        sensitivity = (
            evaluate_sensitivity_probes(probes_data, predictions_by_id)
            if probes_data is not None
            else None
        )
        thresholds = sorted({c for c, _ in pairs} | ({args.threshold} if args.threshold is not None else set()))
        report = build_report(
            pairs,
            target=args.target,
            thresholds=thresholds,
            bins=args.bins,
            labeled=labeled,
            labels=declared_labels,
            sensitivity=sensitivity,
            metadata=metadata,
        )
        failures = check_requirements(report, args.require, args.threshold) if args.require else []
    except (OSError, ValueError, json.JSONDecodeError) as error:
        print(f"model_eval_report: {error}", file=sys.stderr)
        return 2

    print(json.dumps(report, indent=2) if args.json else format_text(report))
    if failures:
        for failure in failures:
            print(f"gate failed: {failure}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
