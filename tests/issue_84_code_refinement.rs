use flow::manifest::{CapabilityProviderMap, CapabilityWhen};
use flow::runtime::{LoopBudgetScope, RunOptions, DEFAULT_KILL_GRACE, DEFAULT_MAX_LOOP_ITERATIONS};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

/// Return all lines in `source` preceding the first `#[cfg(...test...)] mod ...` item.
fn non_test_code_lines(source: &str) -> Vec<(usize, &str)> {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim_start();
        if trimmed.starts_with("#[cfg(")
            && trimmed.contains("test")
            && lines
                .get(index + 1)
                .is_some_and(|next| next.trim_start().starts_with("mod "))
        {
            break;
        }
        let code = lines[index].split("//").next().unwrap_or("");
        out.push((index + 1, code));
        index += 1;
    }
    out
}

#[test]
fn refined_modules_have_no_non_test_too_many_arguments_allows() {
    for (relative, min_lines) in [("src/record.rs", 4000), ("src/manifest.rs", 6000)] {
        let source = fs::read_to_string(repo_path(relative)).expect("read refined source file");
        let lines = non_test_code_lines(&source);
        assert!(
            lines.len() >= min_lines,
            "{relative}: expected at least {min_lines} non-test lines, saw {}",
            lines.len()
        );
        let hits: Vec<usize> = lines
            .iter()
            .filter(|(_, code)| code.contains("clippy::too_many_arguments"))
            .map(|(line_no, _)| *line_no)
            .collect();
        assert!(
            hits.is_empty(),
            "{relative}: found clippy::too_many_arguments in non-test code at lines {hits:?}"
        );
    }
}

#[test]
fn refined_modules_have_no_non_test_unguarded_unwraps() {
    for (relative, min_lines) in [("src/record.rs", 4000), ("src/manifest.rs", 6000)] {
        let source = fs::read_to_string(repo_path(relative)).expect("read refined source file");
        let lines = non_test_code_lines(&source);
        assert!(
            lines.len() >= min_lines,
            "{relative}: expected at least {min_lines} non-test lines, saw {}",
            lines.len()
        );
        let hits: Vec<usize> = lines
            .iter()
            .filter(|(_, code)| code.contains(".unwrap()"))
            .map(|(line_no, _)| *line_no)
            .collect();
        assert!(
            hits.is_empty(),
            "{relative}: found unguarded .unwrap() in non-test code at lines {hits:?}"
        );
    }
}

#[test]
fn refined_modules_handle_mutex_poisoning_without_unwrap() {
    for relative in ["src/record.rs", "src/manifest.rs"] {
        let source = fs::read_to_string(repo_path(relative)).expect("read refined source file");
        let lines = non_test_code_lines(&source);
        let bad: Vec<usize> = lines
            .iter()
            .filter(|(_, code)| code.contains(".lock().unwrap()"))
            .map(|(line_no, _)| *line_no)
            .collect();
        assert!(
            bad.is_empty(),
            "{relative}: found .lock().unwrap() in non-test code at lines {bad:?}"
        );
    }
}

#[test]
fn cargo_toml_denies_unsafe_anti_patterns() {
    let cargo_toml = fs::read_to_string(repo_path("Cargo.toml")).expect("read Cargo.toml");
    assert!(
        cargo_toml.contains(r#"unsafe_op_in_unsafe_fn = "deny""#),
        "Cargo.toml must deny unsafe_op_in_unsafe_fn"
    );
    assert!(
        cargo_toml.contains(r#"undocumented_unsafe_blocks = "deny""#),
        "Cargo.toml must deny undocumented_unsafe_blocks"
    );
}

#[test]
fn large_files_baseline_tracks_budget_and_excludes_refined_sources() {
    let raw = fs::read_to_string(repo_path("tools/large_files_baseline.json"))
        .expect("read tools/large_files_baseline.json");
    let baseline: Value =
        serde_json::from_str(&raw).expect("parse tools/large_files_baseline.json");
    assert_eq!(baseline["schema_version"].as_u64(), Some(1));
    let max_bytes = baseline["max_bytes"]
        .as_u64()
        .expect("baseline max_bytes must be an integer");
    assert!(max_bytes > 0);
    let entries = baseline["entries"]
        .as_array()
        .expect("baseline entries must be an array");
    assert_eq!(
        baseline["total_files"].as_u64(),
        Some(entries.len() as u64),
        "baseline total_files must match entries length"
    );
    let summed_bytes: u64 = entries
        .iter()
        .map(|entry| entry["bytes"].as_u64().expect("entry bytes integer"))
        .sum();
    assert_eq!(
        baseline["total_bytes"].as_u64(),
        Some(summed_bytes),
        "baseline total_bytes must match sum of entry bytes"
    );
    for relative in ["src/record.rs", "src/manifest.rs"] {
        assert!(
            !entries
                .iter()
                .any(|entry| entry["path"].as_str() == Some(relative)),
            "{relative} must not appear in large_files_baseline.json"
        );
        let size = fs::metadata(repo_path(relative))
            .expect("stat refined source file")
            .len();
        assert!(
            size <= max_bytes,
            "{relative} ({size} bytes) exceeds large-file budget ({max_bytes} bytes)"
        );
    }
}

#[test]
fn run_options_new_provides_idiomatic_defaults() {
    let cwd = PathBuf::from("/tmp/example-workspace");
    let options = RunOptions::new(cwd.clone());
    assert_eq!(options.working_directory, cwd);
    assert!(options.inputs.is_empty());
    assert!(options.cache_directory.is_none());
    assert!(!options.trace);
    assert_eq!(options.max_output_bytes, 1024 * 1024);
    assert_eq!(options.max_loop_iterations, DEFAULT_MAX_LOOP_ITERATIONS);
    assert_eq!(options.loop_budget_scope, LoopBudgetScope::PerLoop);
    assert!(options.command_timeout.is_none());
    assert!(options.fs_timeout.is_none());
    assert!(options.total_timeout.is_none());
    assert_eq!(options.kill_grace, DEFAULT_KILL_GRACE);
}

#[test]
fn manifest_capability_types_expose_default_and_builder_ergonomics() {
    let when = CapabilityWhen::default();
    assert!(when.is_empty());
    assert_eq!(when.specificity(), 0);
    assert_eq!(when.priority, 0);

    let default_map = CapabilityProviderMap::default();
    assert!(!default_map.rules_for("package.ensure").is_empty());

    let custom = CapabilityProviderMap::new().with_rule(
        "custom.cap",
        "custom.applet",
        CapabilityWhen::default(),
    );
    assert_eq!(custom.rules_for("custom.cap").len(), 1);
    assert_eq!(custom.rules_for("custom.cap")[0].applet, "custom.applet");
}

#[cfg(feature = "records")]
#[test]
fn record_provenance_default_is_empty() {
    let provenance = flow::record::RecordProvenance::default();
    assert!(provenance.capability_policy_path.is_none());
    assert!(provenance.data_flow_policy_path.is_none());
    assert!(provenance.program_arguments.is_empty());
    assert!(provenance.allow.is_empty());
    assert!(provenance.what_if_fingerprint.is_none());
}
