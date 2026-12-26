//! Issue #466: saved `--what-if --plan-out FILE` reports, direct `--confirm FILE`
//! resolution, mismatch diffs across steps/inputs/cwd/policies/manifests,
//! sensitive value redaction, and offline `plan_diff`.

#![cfg(all(feature = "agent-advisory", not(target_arch = "wasm32")))]

use flow::agent::errors::{GateFailure, CODE_CONFIRM_MISMATCH};
use flow::agent::what_if::{
    describe_changes, diff_reports, plan_diff, read_plan_report, report, resolve_confirm_target,
    write_plan_report, DIFF_PROTOCOL, MAX_PLAN_REPORT_BYTES, PROTOCOL,
};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn sample_plan(steps: Vec<Value>) -> Value {
    json!({
        "protocol": flow::agent::explain::PROTOCOL,
        "steps": steps,
    })
}

fn sample_step(id: &str, line: u64, argv: Value) -> Value {
    json!({
        "id": id,
        "line": line,
        "binary": "printf",
        "process": true,
        "argv": argv,
        "resolved_path": "/usr/bin/printf",
    })
}

fn sample_settings(cwd: &str, inputs: Value) -> Value {
    json!({
        "cwd": cwd,
        "inputs": inputs,
        "executables": {},
        "capability_policy": null,
        "data_flow_policy": null,
        "manifests": [],
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn sample_report(fp: &str, steps: Vec<Value>, cwd: &str, inputs: Value) -> Value {
    report(
        "demo.program",
        fp,
        sample_plan(steps),
        sample_settings(cwd, inputs),
    )
}

fn assert_confirm_mismatch(error: &anyhow::Error, expected_substring: &str) {
    let failure = error
        .downcast_ref::<GateFailure>()
        .unwrap_or_else(|| panic!("expected GateFailure, got: {error:#}"));
    assert_eq!(failure.code, CODE_CONFIRM_MISMATCH);
    assert_eq!(failure.category, "policy");
    assert!(
        failure.message.contains(expected_substring),
        "expected {expected_substring:?} in {:?}",
        failure.message
    );
}

#[test]
fn write_and_read_plan_report_round_trip_and_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reviewed.json");
    let first = sample_report(
        "fp-first",
        vec![sample_step("s1", 1, json!(["one"]))],
        "/work/a",
        json!([]),
    );
    write_plan_report(&path, &first).unwrap();
    let loaded = read_plan_report(&path).unwrap();
    assert_eq!(loaded["protocol"], PROTOCOL);
    assert_eq!(loaded["fingerprint"], "fp-first");
    assert_eq!(loaded, first);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "plan report should be written owner-only");
    }

    // Overwriting an existing regular file succeeds atomically and leaves no temp files.
    let second = sample_report(
        "fp-second",
        vec![sample_step("s1", 1, json!(["two"]))],
        "/work/b",
        json!([]),
    );
    write_plan_report(&path, &second).unwrap();
    assert_eq!(read_plan_report(&path).unwrap(), second);

    let entries: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1, "unexpected leftover files: {entries:?}");
}

#[test]
fn read_plan_report_accepts_legacy_v1_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.json");
    let legacy = report(
        "legacy.program",
        "fp-legacy",
        json!({
            "protocol": flow::agent::explain::LEGACY_PROTOCOL,
            "steps": [],
        }),
        sample_settings("/work", json!([])),
    );
    assert_eq!(legacy["protocol"], "execute.what_if/1");
    write_plan_report(&path, &legacy).unwrap();
    assert_eq!(read_plan_report(&path).unwrap(), legacy);
}

#[test]
fn read_and_write_plan_report_validate_shape_and_json() {
    let dir = tempfile::tempdir().unwrap();

    let bad_json = dir.path().join("bad.json");
    fs::write(&bad_json, "{ not valid json").unwrap();
    assert_confirm_mismatch(
        &read_plan_report(&bad_json).unwrap_err(),
        "not a JSON what-if report",
    );

    let non_object = dir.path().join("array.json");
    fs::write(&non_object, "[]").unwrap();
    assert_confirm_mismatch(
        &read_plan_report(&non_object).unwrap_err(),
        "not a JSON what-if report object",
    );

    let bad_protocol = dir.path().join("bad-proto.json");
    let bad_proto_value = json!({
        "protocol": "execute.what_if/99",
        "fingerprint": "fp-1",
        "plan": {"steps": []},
        "settings": {},
    });
    fs::write(&bad_protocol, bad_proto_value.to_string()).unwrap();
    assert_confirm_mismatch(&read_plan_report(&bad_protocol).unwrap_err(), "protocol");
    assert!(write_plan_report(&bad_protocol, &bad_proto_value).is_err());

    let missing_fp = dir.path().join("no-fp.json");
    let missing_fp_value = json!({
        "protocol": PROTOCOL,
        "fingerprint": "   ",
        "plan": {"steps": []},
        "settings": {},
    });
    fs::write(&missing_fp, missing_fp_value.to_string()).unwrap();
    assert_confirm_mismatch(&read_plan_report(&missing_fp).unwrap_err(), "fingerprint");
    assert!(write_plan_report(&missing_fp, &missing_fp_value).is_err());

    let missing_plan = dir.path().join("no-plan.json");
    fs::write(
        &missing_plan,
        json!({
            "protocol": PROTOCOL,
            "fingerprint": "fp-1",
            "settings": {},
        })
        .to_string(),
    )
    .unwrap();
    assert_confirm_mismatch(
        &read_plan_report(&missing_plan).unwrap_err(),
        "not a what-if report",
    );

    // Directories and trailing separators are refused.
    assert_confirm_mismatch(
        &read_plan_report(dir.path()).unwrap_err(),
        "not a regular file",
    );
    assert!(write_plan_report(dir.path(), &sample_report("fp", vec![], "/", json!([]))).is_err());
    assert!(
        write_plan_report(Path::new(""), &sample_report("fp", vec![], "/", json!([]))).is_err()
    );
    assert!(write_plan_report(
        &dir.path().join("nested/"),
        &sample_report("fp", vec![], "/", json!([]))
    )
    .is_err());
}

#[test]
fn read_plan_report_refuses_oversized_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge.json");
    let file = fs::File::create(&path).unwrap();
    file.set_len(MAX_PLAN_REPORT_BYTES + 1).unwrap();
    drop(file);
    assert_confirm_mismatch(&read_plan_report(&path).unwrap_err(), "larger than");
}

#[cfg(unix)]
#[test]
fn read_and_write_plan_report_and_plan_diff_refuse_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.json");
    let link = dir.path().join("link.json");
    let doc = sample_report(
        "fp-real",
        vec![sample_step("s1", 1, json!(["ok"]))],
        "/work",
        json!([]),
    );
    write_plan_report(&real, &doc).unwrap();
    symlink(&real, &link).unwrap();

    assert_confirm_mismatch(&read_plan_report(&link).unwrap_err(), "symbolic link");
    assert!(write_plan_report(&link, &doc)
        .unwrap_err()
        .to_string()
        .contains("symbolic link"));
    assert_confirm_mismatch(
        &resolve_confirm_target(link.to_str().unwrap()).unwrap_err(),
        "symbolic link",
    );
    assert_confirm_mismatch(&plan_diff(&link, &real, true).unwrap_err(), "symbolic link");
    assert_confirm_mismatch(
        &plan_diff(&real, &link, false).unwrap_err(),
        "symbolic link",
    );

    // Dangling symlinks are also refused rather than treated as bare fingerprints.
    let dangling = dir.path().join("dangling-target");
    symlink(dir.path().join("does-not-exist"), &dangling).unwrap();
    assert_confirm_mismatch(
        &resolve_confirm_target(dangling.to_str().unwrap()).unwrap_err(),
        "symbolic link",
    );
}

#[test]
fn resolve_confirm_target_supports_bare_fingerprints_and_report_files() {
    let dir = tempfile::tempdir().unwrap();

    let bare = resolve_confirm_target("4d2a2fdeadbeef").unwrap();
    assert_eq!(bare.fingerprint, "4d2a2fdeadbeef");
    assert!(bare.report.is_none());

    let report_path = dir.path().join("reviewed.json");
    let doc = sample_report(
        "805ea2feedface",
        vec![sample_step("s1", 1, json!(["one"]))],
        "/work",
        json!([]),
    );
    write_plan_report(&report_path, &doc).unwrap();

    let from_file = resolve_confirm_target(report_path.to_str().unwrap()).unwrap();
    assert_eq!(from_file.fingerprint, "805ea2feedface");
    assert_eq!(from_file.report, Some(doc.clone()));

    // Missing paths that look like report files fail instead of becoming bare fingerprints.
    let missing = dir.path().join("missing.json");
    assert!(resolve_confirm_target(missing.to_str().unwrap()).is_err());
    assert!(resolve_confirm_target("missing.json").is_err());
    assert_confirm_mismatch(
        &resolve_confirm_target("   ").unwrap_err(),
        "requires a plan fingerprint",
    );

    // An existing non-.json file is still loaded as a report file.
    let no_ext = dir.path().join("saved-plan");
    write_plan_report(&no_ext, &doc).unwrap();
    let from_no_ext = resolve_confirm_target(no_ext.to_str().unwrap()).unwrap();
    assert_eq!(from_no_ext.fingerprint, "805ea2feedface");
    assert!(from_no_ext.report.is_some());
}

#[test]
fn diff_covers_step_input_cwd_policy_and_manifest_changes() {
    let mut before = sample_report(
        "fp-before",
        vec![sample_step("s1", 1, json!(["one"]))],
        "/work/a",
        json!([{"name": "env_mode", "type": "string", "source": "other", "value": "dev"}]),
    );
    let mut after = sample_report(
        "fp-after",
        vec![
            sample_step("s1", 1, json!(["two"])),
            sample_step("s2", 2, json!(["added"])),
        ],
        "/work/b",
        json!([{"name": "env_mode", "type": "string", "source": "other", "value": "prod"}]),
    );
    before["settings"]["capability_policy"] = json!({"path": "cap.toml", "sha256": "1111"});
    after["settings"]["capability_policy"] = json!({"path": "cap.toml", "sha256": "2222"});
    before["settings"]["data_flow_policy"] = json!({"path": "df.toml", "sha256": "aaaa"});
    after["settings"]["data_flow_policy"] = json!({"path": "df.toml", "sha256": "bbbb"});
    before["settings"]["manifests"] = json!([{"file": "a.json", "sha256": "cccc"}]);
    after["settings"]["manifests"] = json!([{"file": "a.json", "sha256": "dddd"}]);

    let lines = describe_changes(&diff_reports(&before, &after));
    assert!(
        lines
            .iter()
            .any(|l| l.contains("step s1: argument changed: [\"one\"] -> [\"two\"]")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("step s2 added (line 2)")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("input env_mode changed: \"dev\" -> \"prod\"")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("cwd changed: /work/a -> /work/b")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l == "capability_policy changed"),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l == "data_flow_policy changed"),
        "{lines:?}"
    );
    assert!(lines.iter().any(|l| l == "manifests changed"), "{lines:?}");

    // Changing only cwd produces only the cwd entry.
    let cwd_only_after = sample_report(
        "fp-cwd",
        vec![sample_step("s1", 1, json!(["one"]))],
        "/work/z",
        json!([{"name": "env_mode", "type": "string", "source": "other", "value": "dev"}]),
    );
    let mut cwd_only_before = sample_report(
        "fp-base",
        vec![sample_step("s1", 1, json!(["one"]))],
        "/work/a",
        json!([{"name": "env_mode", "type": "string", "source": "other", "value": "dev"}]),
    );
    cwd_only_before["settings"]["cwd"] = json!("/work/a");
    assert_eq!(
        describe_changes(&diff_reports(&cwd_only_before, &cwd_only_after)),
        vec!["cwd changed: /work/a -> /work/z".to_owned()]
    );
}

#[test]
fn plan_diff_reports_identical_and_changed_json_and_text_with_redaction() {
    let dir = tempfile::tempdir().unwrap();
    let path_a = dir.path().join("a.json");
    let path_b = dir.path().join("b.json");
    let path_same = dir.path().join("same.json");

    let secret_a = json!({"sensitive": true, "hmac_sha256": "deadbeef1111"});
    let secret_b = json!({"sensitive": true, "hmac_sha256": "cafebabe2222"});
    let report_a = sample_report(
        "fp-a",
        vec![sample_step("s1", 1, json!(["one", secret_a.clone()]))],
        "/work/a",
        json!([
            {"name": "TOKEN", "type": "string", "source": "environment", "value": secret_a},
            {"name": "RAW_SECRET", "type": "string", "source": "secret_prompt", "value": "canary-old"},
        ]),
    );
    let report_b = sample_report(
        "fp-b",
        vec![sample_step("s1", 1, json!(["two", secret_b.clone()]))],
        "/work/b",
        json!([
            {"name": "TOKEN", "type": "string", "source": "environment", "value": secret_b},
            {"name": "RAW_SECRET", "type": "string", "source": "secret_prompt", "value": "canary-new"},
        ]),
    );
    write_plan_report(&path_a, &report_a).unwrap();
    write_plan_report(&path_same, &report_a).unwrap();
    write_plan_report(&path_b, &report_b).unwrap();

    // Identical reports in JSON and text.
    let same_json: Value =
        serde_json::from_str(&plan_diff(&path_a, &path_same, true).unwrap()).unwrap();
    assert_eq!(same_json["protocol"], DIFF_PROTOCOL);
    assert_eq!(same_json["identical"], true);
    assert_eq!(same_json["fingerprint_a"], "fp-a");
    assert_eq!(same_json["fingerprint_b"], "fp-a");
    assert_eq!(same_json["changes"], json!([]));
    assert_eq!(same_json["descriptions"], json!([]));

    let same_text = plan_diff(&path_a, &path_same, false).unwrap();
    assert!(
        same_text.contains("plans are identical (fp-a)"),
        "{same_text}"
    );

    // Changed reports in JSON and text: secrets never leak.
    let diff_json_raw = plan_diff(&path_a, &path_b, true).unwrap();
    let diff_json: Value = serde_json::from_str(&diff_json_raw).unwrap();
    assert_eq!(diff_json["protocol"], DIFF_PROTOCOL);
    assert_eq!(diff_json["identical"], false);
    assert_eq!(diff_json["fingerprint_a"], "fp-a");
    assert_eq!(diff_json["fingerprint_b"], "fp-b");
    let changes = diff_json["changes"].as_array().unwrap();
    assert!(changes.iter().any(|c| c["kind"] == "argument_changed"));
    assert!(changes
        .iter()
        .any(|c| c["kind"] == "input_changed" && c["name"] == "TOKEN"));
    assert!(changes
        .iter()
        .any(|c| c["kind"] == "input_changed" && c["name"] == "RAW_SECRET"));
    assert!(changes.iter().any(|c| c["kind"] == "cwd_changed"));
    assert!(diff_json_raw.contains("[sensitive]"), "{diff_json_raw}");
    for leaked in ["deadbeef1111", "cafebabe2222", "canary-old", "canary-new"] {
        assert!(
            !diff_json_raw.contains(leaked),
            "leaked {leaked} in {diff_json_raw}"
        );
    }

    let diff_text = plan_diff(&path_a, &path_b, false).unwrap();
    assert!(
        diff_text.contains("plans differ (fp-a -> fp-b):"),
        "{diff_text}"
    );
    assert!(
        diff_text.contains("step s1: argument changed"),
        "{diff_text}"
    );
    assert!(
        diff_text.contains("cwd changed: /work/a -> /work/b"),
        "{diff_text}"
    );
    assert!(diff_text.contains("[sensitive]"), "{diff_text}");
    for leaked in ["deadbeef1111", "cafebabe2222", "canary-old", "canary-new"] {
        assert!(
            !diff_text.contains(leaked),
            "leaked {leaked} in {diff_text}"
        );
    }

    // Mismatched fingerprints with identical bodies are still not reported as identical.
    let path_fp_only = dir.path().join("fp-only.json");
    let mut fp_only = report_a.clone();
    fp_only["fingerprint"] = json!("fp-different");
    write_plan_report(&path_fp_only, &fp_only).unwrap();
    let fp_only_json: Value =
        serde_json::from_str(&plan_diff(&path_a, &path_fp_only, true).unwrap()).unwrap();
    assert_eq!(fp_only_json["identical"], false);
    assert_eq!(fp_only_json["changes"], json!([]));
    let fp_only_text = plan_diff(&path_a, &path_fp_only, false).unwrap();
    assert!(
        fp_only_text.contains("plans differ (fp-a -> fp-different):"),
        "{fp_only_text}"
    );
    assert!(
        fp_only_text.contains("no difference in the plan or settings recorded"),
        "{fp_only_text}"
    );
}
