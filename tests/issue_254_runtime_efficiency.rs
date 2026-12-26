//! Issue #254: runtime-efficiency budget schema invariants, Wave 11 #542
//! element-log size budget enforcement, and in-process latency/efficiency checks.
use flow::{manifest::Registry, parser, runtime};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn load_json_object(relative_path: &str) -> serde_json::Map<String, Value> {
    let path = repo_root().join(relative_path);
    let raw = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let value: Value =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
    value
        .as_object()
        .unwrap_or_else(|| panic!("{} must contain a JSON object", path.display()))
        .clone()
}

fn require_positive_number(map: &serde_json::Map<String, Value>, key: &str, file: &str) -> f64 {
    let value = map
        .get(key)
        .unwrap_or_else(|| panic!("{file} missing required key {key:?}"));
    assert!(
        !value.is_boolean(),
        "{file}[{key:?}] must be numeric, not boolean"
    );
    let number = value
        .as_f64()
        .unwrap_or_else(|| panic!("{file}[{key:?}] must be a finite number, got {value}"));
    assert!(
        number.is_finite() && number > 0.0,
        "{file}[{key:?}] must be positive and finite, got {number}"
    );
    number
}

#[test]
fn linux_bench_budget_schema_and_efficiency_gates() {
    let budget = load_json_object("tools/linux-bench-budget.json");

    let note = budget
        .get("note")
        .and_then(Value::as_str)
        .expect("linux-bench-budget.json must contain a string 'note'");
    assert!(
        note.contains("234c1fc") && note.contains("measured"),
        "note must keep measured baseline reference"
    );
    assert!(
        note.contains("#254") && note.contains("#542"),
        "note must document #254 and #542 budget additions"
    );

    // Every non-note key must be a strictly positive finite number so existing
    // validators (tools/bench_budget.py and tools/test_check_latency_ratio.py) stay strict.
    for (key, value) in &budget {
        if key == "note" {
            continue;
        }
        assert!(
            !value.is_boolean(),
            "linux-bench-budget.json[{key:?}] must not be boolean"
        );
        let n = value
            .as_f64()
            .unwrap_or_else(|| panic!("linux-bench-budget.json[{key:?}] must be numeric: {value}"));
        assert!(
            n.is_finite() && n > 0.0,
            "linux-bench-budget.json[{key:?}] must be > 0 and finite: {n}"
        );
    }

    for bench in [
        "ten_step_pipeline",
        "for_each_10000",
        "for_each_10000_checkpoint",
        "applet_100",
        "pipe_1mb",
        "parallel_limit_8",
        "parallel_each_10000",
    ] {
        require_positive_number(&budget, &format!("{bench}_median_ms"), "bench");
        require_positive_number(&budget, &format!("{bench}_max_rss_kb"), "bench");
    }

    assert!(require_positive_number(&budget, "ten_step_pipeline_median_ms", "bench") <= 15.0);
    assert!(require_positive_number(&budget, "applet_100_median_ms", "bench") <= 5.0);
    assert!(require_positive_number(&budget, "pipe_1mb_median_ms", "bench") <= 15.0);
    assert!(require_positive_number(&budget, "pipe_1mb_min_mib_per_sec", "bench") >= 100.0);
    assert_eq!(
        require_positive_number(&budget, "parallel_each_10000_max_threads", "bench"),
        65.0
    );
    assert!(
        require_positive_number(
            &budget,
            "parallel_native_idle_group_max_wakeups_per_sec",
            "bench"
        ) > 0.0
    );

    // Startup, JSON, and pipe efficiency gates (#254).
    assert!(require_positive_number(&budget, "startup_median_ms", "bench") <= 2.5);
    assert!(require_positive_number(&budget, "startup_max_rss_kb", "bench") <= 10240.0);
    assert!(require_positive_number(&budget, "json_roundtrip_100_median_ms", "bench") <= 15.0);
    assert!(require_positive_number(&budget, "json_vs_bash_max_ratio", "bench") <= 1.0);
    assert!(require_positive_number(&budget, "startup_vs_bash_max_ratio", "bench") <= 1.25);
    assert!(require_positive_number(&budget, "one_command_vs_bash_max_ratio", "bench") <= 1.25);
    assert!(require_positive_number(&budget, "pipeline_5_vs_bash_max_ratio", "bench") <= 1.5);
    assert!(require_positive_number(&budget, "pipe_100mb_vs_bash_max_ratio", "bench") <= 1.25);

    // Wave 11 #542 element-log size budget invariants.
    let max_bytes =
        require_positive_number(&budget, "for_each_200_elements_log_max_bytes", "bench");
    let max_bpe = require_positive_number(
        &budget,
        "for_each_200_elements_log_max_bytes_per_element",
        "bench",
    );
    let min_ratio = require_positive_number(
        &budget,
        "for_each_200_elements_log_min_reduction_ratio",
        "bench",
    );
    assert!(
        min_ratio >= 5.0,
        "expected >= 5x legacy write-amp reduction"
    );
    assert!(
        max_bytes <= 200.0 * max_bpe,
        "max_bytes ({max_bytes}) must be consistent with 200 * max_bytes_per_element ({})",
        200.0 * max_bpe
    );
}

#[test]
fn linux_latency_budget_schema_and_cross_file_consistency() {
    let latency = load_json_object("tools/linux-latency-budget.json");
    let bench = load_json_object("tools/linux-bench-budget.json");

    let note = latency
        .get("note")
        .and_then(Value::as_str)
        .expect("linux-latency-budget.json must contain a string 'note'");
    assert!(note.contains("234c1fc") && note.contains("#518"));
    assert!(note.contains("#254") && note.contains("#542"));

    for (key, value) in &latency {
        if key == "note" {
            continue;
        }
        assert!(!value.is_boolean(), "latency[{key:?}] must not be boolean");
        let n = value
            .as_f64()
            .unwrap_or_else(|| panic!("latency[{key:?}] must be numeric: {value}"));
        assert!(
            n.is_finite() && n > 0.0,
            "latency[{key:?}] must be > 0 and finite: {n}"
        );
    }

    // Preserve pinned ceilings checked by tools/test_paired_latency.py and
    // tools/test_check_latency_ratio.py.
    assert_eq!(
        require_positive_number(&latency, "one_line_median_ms", "latency"),
        5.0
    );
    assert_eq!(
        require_positive_number(&latency, "ten_step_median_ms", "latency"),
        8.0
    );
    assert!(require_positive_number(&latency, "version_median_ms", "latency") <= 2.5);
    assert!(require_positive_number(&latency, "hot_loop_median_ms", "latency") <= 420.0);
    assert!(require_positive_number(&latency, "version_max_rss_kb", "latency") <= 10240.0);

    for row in ["version", "one_line", "ten_step", "hot_loop"] {
        let median = require_positive_number(&latency, &format!("{row}_median_ms"), "latency");
        let p95 = require_positive_number(&latency, &format!("{row}_p95_ms"), "latency");
        assert!(
            p95 >= median,
            "{row}_p95_ms ({p95}) must be >= {row}_median_ms ({median})"
        );
    }

    // Cross-file alignment between latency and bench budgets.
    assert_eq!(
        require_positive_number(&latency, "version_median_ms", "latency"),
        require_positive_number(&bench, "startup_median_ms", "bench")
    );
    assert_eq!(
        require_positive_number(&latency, "version_max_rss_kb", "latency"),
        require_positive_number(&bench, "startup_max_rss_kb", "bench")
    );
    for ratio_key in [
        "startup_vs_bash_max_ratio",
        "one_command_vs_bash_max_ratio",
        "pipeline_5_vs_bash_max_ratio",
        "json_vs_bash_max_ratio",
        "pipe_100mb_vs_bash_max_ratio",
    ] {
        assert_eq!(
            require_positive_number(&latency, ratio_key, "latency"),
            require_positive_number(&bench, ratio_key, "bench"),
            "ratio ceiling mismatch for {ratio_key}"
        );
    }
    assert_eq!(
        require_positive_number(&latency, "element_log_200_max_bytes", "latency"),
        require_positive_number(&bench, "for_each_200_elements_log_max_bytes", "bench")
    );
    assert_eq!(
        require_positive_number(&latency, "element_log_200_min_reduction_ratio", "latency"),
        require_positive_number(
            &bench,
            "for_each_200_elements_log_min_reduction_ratio",
            "bench"
        )
    );
}

#[test]
fn bench_budget_script_exposes_efficiency_and_element_log_gates() {
    let source = fs::read_to_string(repo_root().join("tools/bench_budget.py"))
        .expect("read tools/bench_budget.py");
    for marker in [
        r#"PROTOCOL = "execute.bench-budget/1""#,
        "ELEMENT_LOG_BUDGET_KEY",
        "EFFICIENCY_GATE_KEYS",
        "evaluate_element_log_metrics",
        "efficiency_gate_summary",
        "--check-element-log",
    ] {
        assert!(
            source.contains(marker),
            "tools/bench_budget.py missing expected marker: {marker}"
        );
    }
}

#[test]
fn in_process_builtin_applet_loop_stays_zero_spawn_and_fast() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry =
        Registry::load(&repo_root().join("manifests")).expect("load repository manifests");
    let program = parser::parse("repeat 100 times\n  run text.trim_final_lf with text \"x\"\n")
        .expect("parse applet_100 program");
    let options = runtime::RunOptions::new(dir.path().to_path_buf());

    // Warm-up pays one-time initialization costs outside measured samples.
    let warm = runtime::run(&program, &registry, &options).expect("warm applet_100");
    assert_eq!(warm.launched_processes, 0);
    assert_eq!(warm.output, b"x");

    let mut samples: Vec<Duration> = (0..7)
        .map(|_| {
            let started = Instant::now();
            let result = runtime::run(&program, &registry, &options).expect("run applet_100");
            let elapsed = started.elapsed();
            assert_eq!(result.launched_processes, 0);
            assert_eq!(result.output, b"x");
            elapsed
        })
        .collect();
    samples.sort();
    let fastest = samples[0];

    let max_allowed = if cfg!(debug_assertions) {
        Duration::from_millis(500)
    } else {
        Duration::from_millis(50)
    };
    assert!(
        fastest < max_allowed,
        "fastest in-process applet_100 run took {fastest:?} (limit {max_allowed:?}); samples={samples:?}"
    );
}

#[test]
fn in_process_json_encode_stays_zero_spawn_and_compact() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let program =
        parser::parse("use value \"runtime-efficiency\" as label\nthen encode label as json\n")
            .expect("parse json program");
    let options = runtime::RunOptions::new(dir.path().to_path_buf());

    let result = runtime::run(&program, &registry, &options).expect("run json program");
    assert_eq!(result.launched_processes, 0);
    assert_eq!(
        String::from_utf8_lossy(&result.output).trim(),
        "\"runtime-efficiency\""
    );
    // Compact single-line encoding must not add pretty-printing bloat.
    assert!(
        result.output.len() <= 24,
        "unexpected JSON output size: {} bytes ({:?})",
        result.output.len(),
        String::from_utf8_lossy(&result.output)
    );
}

#[test]
fn for_each_200_element_log_obeys_committed_size_budget() {
    let budget = load_json_object("tools/linux-bench-budget.json");
    let max_bytes =
        require_positive_number(&budget, "for_each_200_elements_log_max_bytes", "bench") as usize;
    let max_bpe = require_positive_number(
        &budget,
        "for_each_200_elements_log_max_bytes_per_element",
        "bench",
    );
    let min_ratio = require_positive_number(
        &budget,
        "for_each_200_elements_log_min_reduction_ratio",
        "bench",
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let mut program = String::new();
    program.push_str("use value \"before\" as mutable\n");
    for i in 0..20 {
        program.push_str(&format!(
            "use value \"unchanged-binding-payload-{i:02}\" as b{i:02}\n"
        ));
    }
    let mut items: Vec<String> = (0..200).map(|i| format!("\"i{i}\"")).collect();
    items.push("\"STOP\"".to_owned());
    program.push_str(&format!("for each item in [{}]\n", items.join(", ")));
    program.push_str("  if item is \"i100\"\n");
    program.push_str("    use value \"after\" as mutable\n");
    program.push_str("  if item is \"STOP\"\n");
    program.push_str("    read \"stop-flag.txt\"\n");
    program.push_str("  use value item\n");
    program.push_str("use value mutable\n");
    program.push_str("then encode mutable as json\n");
    fs::write(dir.path().join("loop.program"), &program).expect("write loop.program");

    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "loop.program", "--checkpoint", "ck"])
        .current_dir(dir.path())
        .output()
        .expect("run execute");
    assert_ne!(
        output.status.code(),
        Some(0),
        "expected loop to pause at missing stop-flag.txt"
    );

    let log_path: &Path = &dir.path().join("ck").join("elements.jsonl");
    let raw = fs::read_to_string(log_path).expect("read elements.jsonl");
    let commits: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSON line"))
        .filter(|value: &Value| value.get("kind").and_then(Value::as_str) == Some("commit"))
        .collect();
    assert_eq!(commits.len(), 200, "expected 200 committed elements");

    let actual_bytes = raw.len();
    let bpe = actual_bytes as f64 / commits.len() as f64;
    let baseline_line_bytes = serde_json::to_vec(&commits[0]).unwrap().len() + 1;
    let estimated_legacy_bytes = baseline_line_bytes * commits.len();
    let reduction_ratio = estimated_legacy_bytes as f64 / actual_bytes as f64;

    assert!(
        actual_bytes <= max_bytes,
        "elements.jsonl size {actual_bytes} bytes exceeds budget {max_bytes} bytes"
    );
    assert!(
        bpe <= max_bpe,
        "elements.jsonl bytes/element {bpe:.1} exceeds budget {max_bpe:.1}"
    );
    assert!(
        reduction_ratio >= min_ratio,
        "elements.jsonl reduction ratio {reduction_ratio:.2}x is below budget {min_ratio:.2}x"
    );
}
