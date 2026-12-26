//! Issue #542: eliminate per-element checkpoint write amplification in `elements.jsonl`.
//!
//! Verifies end-to-end that:
//! 1. A 200-element `for each` loop with unchanged `cwd` and 20 unchanged bindings
//!    omits `cwd`, `bindings`, and `bindings_delta` on steady iterations, writing
//!    dramatically fewer bytes than repeating the full state per line.
//! 2. Mutating a binding mid-loop emits a compact `bindings_delta` containing only the
//!    changed key, and replays to the exact mutated state across crash/resume.
//! 3. A legacy full-state `elements.jsonl` (byte-array `cwd`, hex `output`, full
//!    `bindings` map) remains accepted by `execute checkpoint status` and preserves
//!    backward-compatible element log layout.
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::tempdir;

fn execute(args: &[&str], directory: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(args)
        .current_dir(directory)
        .output()
        .unwrap()
}

fn write_200_element_program(directory: &Path) -> String {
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
    fs::write(directory.join("loop.program"), &program).unwrap();
    program
}

#[test]
fn for_each_200_elements_delta_encodes_cwd_and_bindings_and_resumes_mutated_state() {
    let dir = tempdir().unwrap();
    write_200_element_program(dir.path());

    // Element 200 ("STOP") fails because stop-flag.txt does not exist yet,
    // leaving all 200 committed elements (0..=199) in elements.jsonl.
    let first = execute(&["run", "loop.program", "--checkpoint", "ck"], dir.path());
    assert_ne!(
        first.status.code(),
        Some(0),
        "expected loop to pause at missing stop-flag.txt; stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    let log_path = dir.path().join("ck").join("elements.jsonl");
    let raw = fs::read_to_string(&log_path).expect("elements.jsonl should exist mid-loop");
    let commits: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSON line"))
        .filter(|value: &Value| value.get("kind").and_then(Value::as_str) == Some("commit"))
        .collect();
    assert_eq!(commits.len(), 200, "expected 200 committed element records");

    // Line 0 carries the baseline cwd and full bindings snapshot (20 outer + mutable + stdout flag).
    let baseline = &commits[0]["state"];
    assert!(
        baseline["cwd"].is_string(),
        "baseline cwd should be encoded as compact text: {baseline}"
    );
    let baseline_bindings = baseline["bindings"]
        .as_object()
        .expect("baseline commit must carry full bindings map");
    assert!(
        baseline_bindings.len() >= 21,
        "expected at least 21 bindings on baseline commit, got {}",
        baseline_bindings.len()
    );

    // Steady iterations (everything except index 0 and index 100) omit cwd, bindings,
    // and bindings_delta, and encode UTF-8 output as compact `text` (never hex `output`).
    let mut delta_indices = Vec::new();
    for commit in commits.iter().skip(1) {
        let index = commit["index"].as_u64().unwrap();
        let state = &commit["state"];
        assert!(
            state.get("cwd").is_none(),
            "element {index} repeated unchanged cwd: {commit}"
        );
        assert!(
            state.get("bindings").is_none(),
            "element {index} repeated full bindings map: {commit}"
        );
        assert!(
            state.get("output").is_none(),
            "element {index} used legacy hex output field: {commit}"
        );
        assert_eq!(
            state["text"].as_str(),
            Some(format!("i{index}").as_str()),
            "element {index} should encode UTF-8 output as plain text"
        );
        if let Some(delta) = state.get("bindings_delta") {
            let set = delta["set"].as_object().expect("delta should have set map");
            assert_eq!(
                set.keys().map(String::as_str).collect::<Vec<_>>(),
                vec!["mutable"],
                "element {index} delta should contain only the mutated binding: {delta}"
            );
            assert!(
                delta.get("removed").is_none(),
                "element {index} should not remove any binding: {delta}"
            );
            delta_indices.push(index);
        }
    }
    assert_eq!(
        delta_indices,
        vec![100],
        "only element 100 should emit a bindings_delta"
    );

    // Estimate what the legacy full-state format would have written for the same 200 commits.
    let baseline_line_bytes = serde_json::to_vec(&commits[0]).unwrap().len() + 1;
    let estimated_legacy_bytes = baseline_line_bytes * commits.len();
    let actual_bytes = raw.len();
    assert!(
        actual_bytes * 5 < estimated_legacy_bytes,
        "expected >5x reduction: actual={actual_bytes}, estimated_legacy={estimated_legacy_bytes}"
    );

    // Unblock element 200 and resume: mutated binding must survive crash/resume.
    fs::write(dir.path().join("stop-flag.txt"), "go").unwrap();
    let resumed = execute(
        &[
            "resume",
            "loop.program",
            "--checkpoint",
            "ck",
            "--retry-uncertain",
        ],
        dir.path(),
    );
    assert_eq!(
        resumed.status.code(),
        Some(0),
        "resume failed: stdout={} stderr={}",
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&resumed.stdout).trim(),
        "\"after\"",
        "mutated outer binding should replay accurately across crash/resume"
    );
}

#[test]
fn legacy_full_state_elements_log_is_still_accepted_by_checkpoint_status() {
    let dir = tempdir().unwrap();
    // Write a minimal legacy full-state elements.jsonl (byte-array cwd, hex output, full bindings).
    let legacy = concat!(
        r#"{"kind":"begin","index":0,"fingerprint":"fp-0","uncertain":false}"#,
        "\n",
        r#"{"kind":"commit","index":0,"fingerprint":"fp-0","state":{"cwd":[47,116,109,112],"output":"4930","bindings":{}}}"#,
        "\n",
        r#"{"kind":"begin","index":1,"fingerprint":"fp-1","uncertain":true}"#,
        "\n",
    );
    let ck_real = dir.path().join("ck_real");
    fs::write(
        dir.path().join("pause.program"),
        "for each item in [\"a\", \"b\"]\n  read item\n",
    )
    .unwrap();
    let _ = execute(
        &["run", "pause.program", "--checkpoint", "ck_real"],
        dir.path(),
    );
    fs::write(ck_real.join("elements.jsonl"), legacy).unwrap();
    let status = execute(
        &["checkpoint", "status", ck_real.to_str().unwrap(), "--json"],
        dir.path(),
    );
    assert_eq!(
        status.status.code(),
        Some(0),
        "checkpoint status should accept legacy elements.jsonl; stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    let summary: Value = serde_json::from_slice(&status.stdout).expect("valid JSON status");
    assert!(
        summary.is_object(),
        "expected JSON status object, got {summary}"
    );
}
