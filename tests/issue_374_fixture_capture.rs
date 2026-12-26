#![cfg(feature = "model")]
//! Issue #374: model fixture capture and replay — record once, replay by
//! canonical request hash, enforce live-capture policy gates, and lint
//! fixture directories without leaking contents.

use flow::ast::Value;
use flow::capabilities::{
    authorize_model_endpoint_params, authorize_model_fixture_capture,
    authorize_model_fixture_operation, canonical_model_request_json, command_for,
    lint_model_fixture_dir, model_fixture_path, model_request_hash, record_model_fixture,
    replay_model_fixture_by_hash, run_model_fixture_policy, set_run_model_fixture_policy,
    verify_model_fixture_bytes, AppletGrant, CapabilityPolicy, FilesystemGrant, FixtureLintIssue,
    FixtureLintKind, ModelFixtureMode, ModelFixturePolicy,
};
use flow::contracts::Sensitivity;
use flow::manifest::Registry;
use flow::models::{diagnostic, fixture_miss_field, lint_fixture_dir, run as run_model};
use flow::security::{DataFlowPolicy, PolicyError, SensitivitySet};
use flow::working_dir::WorkingDirectory;
use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MODEL_HELPER: &str = env!("CARGO_BIN_EXE_execute-model");

fn model_registry() -> Registry {
    Registry::from_sources(&[
        include_str!("../manifests/jev.classify.json"),
        include_str!("../manifests/llm.ask.json"),
    ])
    .expect("bundled model manifests load cleanly")
}

fn install_fs_policy(
    registry: &Registry,
    applet: &str,
    read_dirs: Vec<PathBuf>,
    write_dirs: Vec<PathBuf>,
) {
    let mut capabilities =
        BTreeSet::from(["process.exec".to_owned(), "network.connect".to_owned()]);
    if !read_dirs.is_empty() {
        capabilities.insert("filesystem.read".to_owned());
    }
    if !write_dirs.is_empty() {
        capabilities.insert("filesystem.write".to_owned());
    }
    let grant = AppletGrant {
        capabilities,
        binary_sha256: None,
        environment: BTreeSet::new(),
        filesystem: FilesystemGrant {
            read: read_dirs,
            write: write_dirs,
        },
        network: true,
        network_origins: BTreeSet::new(),
        sandbox_required: false,
        resource_limits: None,
    };
    registry.set_host_state(Some(CapabilityPolicy {
        version: 1,
        applets: BTreeMap::from([(applet.to_owned(), grant)]),
        host: None,
        host_environment: BTreeSet::new(),
        deny_privileged: false,
        allow_wrappers: BTreeSet::new(),
    }));
}

fn jev_classify_response(choice: &str, confidence: f64) -> JsonValue {
    let other = 1.0 - confidence;
    json!({
        "model": "jev-latest",
        "answers": {
            "decision": {
                "type": "choice",
                "choice": choice,
                "confidence": confidence,
                "probabilities": { "urgent": confidence, "other": other }
            }
        },
        "usage": { "input_tokens": 5, "output_tokens": 2 }
    })
}

fn openai_generate_response(text: &str) -> JsonValue {
    json!({
        "model": "model-under-test",
        "status": "completed",
        "error": null,
        "incomplete_details": null,
        "output": [{
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text }]
        }],
        "usage": { "input_tokens": 3, "output_tokens": 2 }
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn jev_classify_args(dir: &Path) -> Vec<String> {
    [
        "classify",
        "--provider",
        "jev",
        "--model",
        "jev-latest",
        "--question",
        "Is this urgent?",
        "--labels",
        "urgent",
        "other",
        "--minimum",
        "80",
        "--fixture-dir",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain([dir.to_string_lossy().into_owned()])
    .collect()
}

fn command_args(command: &Command) -> Vec<String> {
    command
        .get_args()
        .map(|arg: &OsStr| arg.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn record_once_replay_by_hash_and_lint_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("fixtures");
    let registry = model_registry();
    install_fs_policy(
        &registry,
        "jev.classify",
        vec![dir.clone()],
        vec![dir.clone()],
    );
    set_run_model_fixture_policy(
        &registry,
        Some(ModelFixturePolicy::record(dir.to_str().unwrap(), true).unwrap()),
    )
    .unwrap();

    // Unsorted keys must canonicalize to the exact hash `src/models.rs` uses.
    let request = json!({
        "state": "production outage",
        "minimum": 80,
        "labels": ["urgent", "other"],
        "question": "Is this urgent?",
        "model": "jev-latest",
        "kind": "classify",
        "provider": "jev"
    });
    let expected_canonical = canonical_model_request_json(&request);
    let expected_hash = sha256_hex(&serde_json::to_vec(&expected_canonical).unwrap());
    let actual_hash = model_request_hash(&request).unwrap();
    assert_eq!(actual_hash, expected_hash);
    assert_eq!(
        model_fixture_path(&dir, &request).unwrap(),
        dir.join(format!("{expected_hash}.json"))
    );

    let first_response = jev_classify_response("urgent", 0.92);
    let public = SensitivitySet::from_label(Sensitivity::Public);
    let written = record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &request,
        &first_response,
        &public,
    )
    .unwrap();
    assert_eq!(written, dir.join(format!("{expected_hash}.json")));

    // Record-once: re-recording the same semantic request refuses to overwrite.
    let different_order = json!({
        "provider": "jev",
        "kind": "classify",
        "model": "jev-latest",
        "question": "Is this urgent?",
        "labels": ["urgent", "other"],
        "minimum": 80,
        "state": "production outage"
    });
    let second_response = jev_classify_response("other", 0.55);
    let error = record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &different_order,
        &second_response,
        &public,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("already exists"),
        "unexpected overwrite error: {error:#}"
    );

    // Replay through capabilities helper returns the original recorded response.
    let replayed = replay_model_fixture_by_hash(&dir, &different_order).unwrap();
    assert_eq!(replayed, first_response);

    // Replay through `flow::models::run` succeeds using the exact same hash.
    let mut input: &[u8] = b"production outage";
    let mut output = Vec::new();
    run_model(&jev_classify_args(&dir), &mut input, &mut output).unwrap();
    let result: JsonValue = serde_json::from_slice(&output).unwrap();
    assert_eq!(result["transport"], "fixture");
    assert_eq!(result["label"], "urgent");
    assert_eq!(result["confidence_percent"], 92);
    assert_eq!(result["accepted"], true);

    // Both linters report the recorded directory as completely clean.
    assert!(lint_model_fixture_dir(&dir).unwrap().is_empty());
    assert!(lint_fixture_dir(dir.to_str().unwrap()).unwrap().is_empty());
}

#[test]
fn fixture_capture_policy_denies_accidental_live_network_unless_explicitly_permitted() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("fixtures");
    let other_dir = temp.path().join("other");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    let registry = model_registry();
    install_fs_policy(
        &registry,
        "jev.classify",
        vec![temp.path().to_path_buf(), dir.clone(), other_dir.clone()],
        vec![dir.clone(), other_dir.clone()],
    );
    let cwd = WorkingDirectory::plain(temp.path().to_path_buf());
    let public = SensitivitySet::from_label(Sensitivity::Public);
    let request = json!({
        "provider": "jev",
        "kind": "classify",
        "model": "jev-latest",
        "state": "s",
        "question": "q?",
        "labels": ["a", "b"],
        "minimum": 0
    });
    let response = jev_classify_response("a", 0.9);
    let base_argv = [
        "classify",
        "--provider",
        "jev",
        "--question",
        "q?",
        "--labels",
        "a",
        "b",
    ];

    // Record mode with allow_live_capture = false denies live capture & writes.
    set_run_model_fixture_policy(
        &registry,
        Some(ModelFixturePolicy::record(dir.to_str().unwrap(), false).unwrap()),
    )
    .unwrap();
    assert!(
        authorize_model_fixture_operation(&registry, "jev.classify", temp.path(), true).is_err()
    );
    assert!(
        authorize_model_fixture_capture(&registry, "jev.classify", temp.path(), &public).is_err()
    );
    assert!(record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &request,
        &response,
        &public
    )
    .is_err());
    assert!(command_for(
        Path::new(MODEL_HELPER),
        base_argv,
        &registry,
        "jev.classify",
        &cwd
    )
    .is_err());

    // Replay mode denies live capture & writes, and appends --fixture-dir.
    set_run_model_fixture_policy(
        &registry,
        Some(ModelFixturePolicy::replay(dir.to_str().unwrap()).unwrap()),
    )
    .unwrap();
    assert!(
        authorize_model_fixture_operation(&registry, "jev.classify", temp.path(), true).is_err()
    );
    assert!(
        authorize_model_fixture_operation(&registry, "jev.classify", temp.path(), false).is_ok()
    );
    assert!(record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &request,
        &response,
        &public
    )
    .is_err());
    let replay_cmd = command_for(
        Path::new(MODEL_HELPER),
        base_argv,
        &registry,
        "jev.classify",
        &cwd,
    )
    .unwrap();
    let args = command_args(&replay_cmd);
    assert!(args
        .windows(2)
        .any(|pair| { pair[0] == "--fixture-dir" && pair[1] == dir.to_string_lossy() }));

    // An explicit --fixture after --act-on keeps its own fixture instead of
    // having --fixture-dir appended under replay mode.
    let act_on_argv = [
        "classify",
        "--provider",
        "jev",
        "--question",
        "q?",
        "--labels",
        "a",
        "b",
        "--act-on",
        "a",
        "b",
        "--fixture",
        "explicit.json",
    ];
    let explicit_cmd = command_for(
        Path::new(MODEL_HELPER),
        act_on_argv,
        &registry,
        "jev.classify",
        &cwd,
    )
    .unwrap();
    assert!(!command_args(&explicit_cmd)
        .iter()
        .any(|arg| arg == "--fixture-dir"));

    // Lint mode denies live capture, writes, and live spawn.
    set_run_model_fixture_policy(
        &registry,
        Some(ModelFixturePolicy::lint(dir.to_str().unwrap()).unwrap()),
    )
    .unwrap();
    assert!(
        authorize_model_fixture_operation(&registry, "jev.classify", temp.path(), true).is_err()
    );
    assert!(
        authorize_model_fixture_operation(&registry, "jev.classify", temp.path(), false).is_ok()
    );
    assert!(record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &request,
        &response,
        &public
    )
    .is_err());
    assert!(command_for(
        Path::new(MODEL_HELPER),
        base_argv,
        &registry,
        "jev.classify",
        &cwd
    )
    .is_err());

    // Record mode with allow_live_capture = true authorizes capture inside dir,
    // still refuses writes outside dir, and still refuses Secret persistence.
    set_run_model_fixture_policy(
        &registry,
        Some(ModelFixturePolicy::record(dir.to_str().unwrap(), true).unwrap()),
    )
    .unwrap();
    assert!(
        authorize_model_fixture_operation(&registry, "jev.classify", temp.path(), true).is_ok()
    );
    assert!(
        authorize_model_fixture_capture(&registry, "jev.classify", temp.path(), &public).is_ok()
    );
    let secret = SensitivitySet::from_label(Sensitivity::Secret);
    let err = authorize_model_fixture_capture(&registry, "jev.classify", temp.path(), &secret)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<PolicyError>(),
        Some(&PolicyError::SecretPersistenceDenied)
    );
    assert!(record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &other_dir,
        &request,
        &response,
        &public
    )
    .is_err());
    assert!(command_for(
        Path::new(MODEL_HELPER),
        base_argv,
        &registry,
        "jev.classify",
        &cwd
    )
    .is_ok());
    assert!(std::fs::read_dir(&other_dir).unwrap().next().is_none());
}

#[test]
fn record_model_fixture_enforces_secret_persistence_and_data_flow_policy() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("fixtures");
    let registry = model_registry();
    install_fs_policy(
        &registry,
        "jev.classify",
        vec![dir.clone()],
        vec![dir.clone()],
    );
    set_run_model_fixture_policy(
        &registry,
        Some(ModelFixturePolicy::record(dir.to_str().unwrap(), true).unwrap()),
    )
    .unwrap();
    let request = json!({
        "provider": "jev",
        "kind": "classify",
        "model": "jev-latest",
        "state": "secret payload",
        "question": "q?",
        "labels": ["a", "b"],
        "minimum": 0
    });
    let response = jev_classify_response("a", 0.9);

    // Plaintext Secret is always refused even with no DataFlowPolicy.
    let secret = SensitivitySet::from_label(Sensitivity::Secret);
    let err = record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &request,
        &response,
        &secret,
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<PolicyError>(),
        Some(&PolicyError::SecretPersistenceDenied)
    );
    assert!(!dir.exists());

    // DataFlowPolicy allowing only `public` for `persistence.record`.
    registry.set_host_state(
        DataFlowPolicy::from_json(br#"{"version":1,"persistence":{"record":["public"]}}"#).unwrap(),
    );
    for denied_label in [Sensitivity::Confidential, Sensitivity::Unknown] {
        let denied = SensitivitySet::from_label(denied_label);
        let err = record_model_fixture(
            &registry,
            "jev.classify",
            temp.path(),
            &dir,
            &request,
            &response,
            &denied,
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<PolicyError>(),
            Some(&PolicyError::PersistenceDenied)
        );
    }
    assert!(!dir.exists());

    let public = SensitivitySet::from_label(Sensitivity::Public);
    let path = record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &request,
        &response,
        &public,
    )
    .unwrap();
    assert!(path.is_file());
}

#[test]
fn record_model_fixture_enforces_capability_policy_write_grant() {
    let temp = tempfile::tempdir().unwrap();
    let allowed = temp.path().join("allowed");
    let denied = temp.path().join("denied");
    let registry = model_registry();
    install_fs_policy(
        &registry,
        "jev.classify",
        vec![allowed.clone(), denied.clone()],
        vec![allowed.clone()],
    );
    let public = SensitivitySet::from_label(Sensitivity::Public);
    let request = json!({"provider":"jev","kind":"classify","model":"jev-latest","state":"x","question":"q","labels":["a","b"],"minimum":0});
    let response = jev_classify_response("a", 0.9);

    assert!(record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &denied,
        &request,
        &response,
        &public
    )
    .is_err());
    assert!(!denied.exists());

    let path = record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &allowed,
        &request,
        &response,
        &public,
    )
    .unwrap();
    assert!(path.is_file());
}

#[test]
fn hash_mismatch_and_semantic_miss_fail_closed_without_leaking_values() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("fixtures");
    let registry = model_registry();
    install_fs_policy(
        &registry,
        "jev.classify",
        vec![dir.clone()],
        vec![dir.clone()],
    );
    let sentinel = "SENSITIVE_SENTINEL_PAYLOAD_987654";
    let request = json!({
        "provider": "jev",
        "kind": "classify",
        "model": "jev-latest",
        "state": sentinel,
        "question": "Is this urgent?",
        "labels": ["urgent", "other"],
        "minimum": 80
    });
    let response = jev_classify_response("urgent", 0.95);
    let written = record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &request,
        &response,
        &SensitivitySet::from_label(Sensitivity::Public),
    )
    .unwrap();

    // Changed question misses by hash and reports only the field name.
    let mut args = jev_classify_args(&dir);
    args[6] = "Is this low priority?".to_owned();
    let mut input: &[u8] = sentinel.as_bytes();
    let err = run_model(&args, &mut input, &mut Vec::new()).unwrap_err();
    assert_eq!(diagnostic(&err), "fixture_missing");
    assert_eq!(fixture_miss_field(&err), Some("question"));
    assert!(!format!("{err:#}").contains(sentinel));
    assert!(!format!("{err:#}").contains("Is this low priority?"));

    // Rename recorded fixture to a wrong 64-hex hash -> lint and replay fail.
    let wrong_name = format!("{}.json", "a".repeat(64));
    let wrong_path = dir.join(&wrong_name);
    std::fs::copy(&written, &wrong_path).unwrap();
    let issues = lint_model_fixture_dir(&dir).unwrap();
    assert_eq!(
        issues,
        vec![FixtureLintIssue {
            file_name: wrong_name.clone(),
            kind: FixtureLintKind::HashMismatch,
        }]
    );
    assert_eq!(
        lint_fixture_dir(dir.to_str().unwrap()).unwrap(),
        vec![wrong_name.clone()]
    );
    let err = replay_model_fixture_by_hash(
        &dir,
        &json!({
            "provider": "jev",
            "kind": "classify",
            "model": "jev-latest",
            "state": "other-state",
            "question": "Is this urgent?",
            "labels": ["urgent", "other"],
            "minimum": 80
        }),
    )
    .unwrap_err();
    assert!(err.to_string().contains("unreadable"));
    assert!(!err.to_string().contains(sentinel));

    // Tamper with `expected_request` in place under the original hash filename.
    std::fs::remove_file(&wrong_path).unwrap();
    let mut tampered = request.clone();
    tampered["state"] = json!("tampered-state");
    std::fs::write(
        &written,
        json!({ "expected_request": tampered, "response": response }).to_string(),
    )
    .unwrap();
    let mut input: &[u8] = sentinel.as_bytes();
    let err = run_model(&jev_classify_args(&dir), &mut input, &mut Vec::new()).unwrap_err();
    assert_eq!(diagnostic(&err), "fixture_mismatch");
    let err = replay_model_fixture_by_hash(&dir, &request).unwrap_err();
    assert!(err.to_string().contains("hash_mismatch"));
    assert!(!err.to_string().contains(sentinel));
}

#[test]
fn lint_classifies_every_fixture_corruption_without_echoing_contents() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("fixtures");
    std::fs::create_dir_all(&dir).unwrap();
    let secret_marker = "DO_NOT_ECHO_FIXTURE_BODY_SECRET";

    let valid_req = json!({"provider":"jev","kind":"judge","model":"jev-latest","state":"ok","question":"q?","minimum":0});
    let valid_hash = model_request_hash(&valid_req).unwrap();
    let valid_body =
        json!({"expected_request": valid_req, "response": {"model":"jev-latest"}}).to_string();
    let valid_path = dir.join(format!("{valid_hash}.json"));
    std::fs::write(&valid_path, &valid_body).unwrap();

    // Non-.json entry.
    std::fs::write(dir.join("notes.txt"), secret_marker).unwrap();

    // Invalid filename stems.
    let upper_name = format!("{}.json", valid_hash.to_ascii_uppercase());
    std::fs::write(dir.join(&upper_name), &valid_body).unwrap();
    std::fs::write(dir.join("not-a-hash.json"), &valid_body).unwrap();

    // Invalid JSON (syntax error carrying a secret marker).
    let bad_json_name = format!("{}.json", "1".repeat(64));
    std::fs::write(dir.join(&bad_json_name), format!("{{bad {secret_marker}")).unwrap();

    // Duplicate key JSON.
    let dup_key_name = format!("{}.json", "2".repeat(64));
    std::fs::write(
        dir.join(&dup_key_name),
        r#"{"expected_request":{"a":1,"a":2},"response":{}}"#,
    )
    .unwrap();

    // Extra top-level key -> InvalidShape.
    let extra_req = json!({"k": "extra"});
    let extra_name = format!("{}.json", model_request_hash(&extra_req).unwrap());
    std::fs::write(
        dir.join(&extra_name),
        json!({"expected_request": extra_req, "response": {}, "extra": secret_marker}).to_string(),
    )
    .unwrap();

    // Non-object response -> InvalidShape.
    let bad_resp_req = json!({"k": "bad-resp"});
    let bad_resp_name = format!("{}.json", model_request_hash(&bad_resp_req).unwrap());
    std::fs::write(
        dir.join(&bad_resp_name),
        json!({"expected_request": bad_resp_req, "response": "not-an-object"}).to_string(),
    )
    .unwrap();

    // Stale hash -> HashMismatch.
    let mismatch_name = format!("{}.json", "3".repeat(64));
    std::fs::write(dir.join(&mismatch_name), &valid_body).unwrap();

    // Directory entry -> NotRegularFile.
    std::fs::create_dir(dir.join("subdir.json")).unwrap();

    let mut expected = vec![
        FixtureLintIssue {
            file_name: bad_json_name,
            kind: FixtureLintKind::InvalidJson,
        },
        FixtureLintIssue {
            file_name: dup_key_name,
            kind: FixtureLintKind::InvalidJson,
        },
        FixtureLintIssue {
            file_name: extra_name,
            kind: FixtureLintKind::InvalidShape,
        },
        FixtureLintIssue {
            file_name: bad_resp_name,
            kind: FixtureLintKind::InvalidShape,
        },
        FixtureLintIssue {
            file_name: mismatch_name,
            kind: FixtureLintKind::HashMismatch,
        },
        FixtureLintIssue {
            file_name: "not-a-hash.json".to_owned(),
            kind: FixtureLintKind::InvalidName,
        },
        FixtureLintIssue {
            file_name: "notes.txt".to_owned(),
            kind: FixtureLintKind::NotJsonFile,
        },
        FixtureLintIssue {
            file_name: "subdir.json".to_owned(),
            kind: FixtureLintKind::NotRegularFile,
        },
        FixtureLintIssue {
            file_name: upper_name,
            kind: FixtureLintKind::InvalidName,
        },
    ];

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link_name = format!("{}.json", "4".repeat(64));
        symlink(&valid_path, dir.join(&link_name)).unwrap();
        expected.push(FixtureLintIssue {
            file_name: link_name,
            kind: FixtureLintKind::NotRegularFile,
        });
    }
    expected.sort();

    let issues = lint_model_fixture_dir(&dir).unwrap();
    assert_eq!(issues, expected);
    let serialized = serde_json::to_string(&issues).unwrap();
    assert!(!serialized.contains(secret_marker));

    let mut expected_names: Vec<String> = expected.into_iter().map(|i| i.file_name).collect();
    expected_names.sort();
    assert_eq!(
        lint_fixture_dir(dir.to_str().unwrap()).unwrap(),
        expected_names
    );
}

#[test]
fn fixture_capture_rejects_invalid_inputs_and_policy_json() {
    assert!(ModelFixturePolicy::replay("").is_err());
    assert!(ModelFixturePolicy::replay("bad\0dir").is_err());
    assert!(ModelFixturePolicy::record("", true).is_err());
    assert!(ModelFixturePolicy::lint("").is_err());

    let parsed: ModelFixturePolicy =
        serde_json::from_str(r#"{"mode":"record","dir":"fixtures"}"#).unwrap();
    assert_eq!(parsed.mode, ModelFixtureMode::Record);
    assert!(!parsed.allow_live_capture);
    assert!(serde_json::from_str::<ModelFixturePolicy>(
        r#"{"mode":"record","dir":"fixtures","extra":true}"#
    )
    .is_err());

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("fixtures");
    let registry = model_registry();
    let public = SensitivitySet::from_label(Sensitivity::Public);
    assert!(record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &json!(["not-an-object"]),
        &json!({}),
        &public
    )
    .is_err());
    assert!(record_model_fixture(
        &registry,
        "jev.classify",
        temp.path(),
        &dir,
        &json!({"a": 1}),
        &json!("not-an-object"),
        &public
    )
    .is_err());

    // Direct byte verifier rejects uppercase hex stems even with valid JSON.
    let req = json!({"a": 1});
    let hash = model_request_hash(&req).unwrap();
    let bytes = json!({"expected_request": req, "response": {}}).to_string();
    assert_eq!(
        verify_model_fixture_bytes(
            &format!("{}.json", hash.to_ascii_uppercase()),
            bytes.as_bytes()
        ),
        Err(FixtureLintKind::InvalidName)
    );
    assert_eq!(
        verify_model_fixture_bytes(&format!("{hash}.json"), bytes.as_bytes()),
        Ok(())
    );
}

#[test]
fn replay_policy_clears_when_switching_to_record_mode() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("fixtures");
    let registry = model_registry();
    registry.set_host_state(
        DataFlowPolicy::from_json(
            br#"{"version":1,"remote_sinks":{"https://api.typesafe.ai":{"allow":["public"]}}}"#,
        )
        .unwrap(),
    );
    let jev = registry.resolve("jev.classify").unwrap().clone();
    let params = BTreeMap::from([
        ("question".to_owned(), Value::String("urgent?".to_owned())),
        (
            "labels".to_owned(),
            Value::List(vec![Value::String("a".into()), Value::String("b".into())]),
        ),
    ]);
    let confidential = SensitivitySet::from_label(Sensitivity::Confidential);

    set_run_model_fixture_policy(
        &registry,
        Some(ModelFixturePolicy::replay(dir.to_str().unwrap()).unwrap()),
    )
    .unwrap();
    assert_eq!(
        run_model_fixture_policy(&registry).map(|p| p.mode),
        Some(ModelFixtureMode::Replay)
    );
    assert!(authorize_model_endpoint_params(
        &registry,
        &jev,
        &params,
        &BTreeMap::new(),
        &confidential
    )
    .is_ok());

    // Switching to Record mode removes the hermetic replay exemption.
    set_run_model_fixture_policy(
        &registry,
        Some(ModelFixturePolicy::record(dir.to_str().unwrap(), true).unwrap()),
    )
    .unwrap();
    let err =
        authorize_model_endpoint_params(&registry, &jev, &params, &BTreeMap::new(), &confidential)
            .unwrap_err();
    assert_eq!(
        err.downcast_ref::<PolicyError>(),
        Some(&PolicyError::DataFlowDenied)
    );

    set_run_model_fixture_policy(&registry, None).unwrap();
    assert!(run_model_fixture_policy(&registry).is_none());
}

#[test]
fn execute_model_binary_replays_recorded_fixture_offline_without_network_or_keys() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("fixtures");
    let registry = model_registry();
    install_fs_policy(&registry, "llm.ask", vec![dir.clone()], vec![dir.clone()]);
    let request = json!({
        "provider": "openai",
        "kind": "generate",
        "model": "model-under-test",
        "state": "hello offline world",
        "instruction": "echo summary"
    });
    record_model_fixture(
        &registry,
        "llm.ask",
        temp.path(),
        &dir,
        &request,
        &openai_generate_response("captured summary"),
        &SensitivitySet::from_label(Sensitivity::Public),
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let endpoint = format!(
        "http://127.0.0.1:{}/v1/responses",
        listener.local_addr().unwrap().port()
    );
    listener.set_nonblocking(true).unwrap();
    let monitor = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if listener.accept().is_ok() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    });

    let run_offline = |state: &[u8]| {
        let mut child = Command::new(MODEL_HELPER)
            .args([
                "generate",
                "--provider",
                "openai",
                "--model",
                "model-under-test",
                "--instruction",
                "echo summary",
                "--endpoint",
                &endpoint,
                "--fixture-dir",
            ])
            .arg(&dir)
            .env_clear()
            .env("EXECUTE_MODELS_OFFLINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn execute-model");
        child.stdin.take().unwrap().write_all(state).unwrap();
        child.wait_with_output().unwrap()
    };

    let hit = run_offline(b"hello offline world");
    assert!(
        hit.status.success(),
        "offline fixture replay failed: {}",
        String::from_utf8_lossy(&hit.stderr)
    );
    let parsed: JsonValue = serde_json::from_slice(&hit.stdout).unwrap();
    assert_eq!(parsed["transport"], "fixture");
    assert_eq!(parsed["text"], "captured summary");

    let miss = run_offline(b"unrecorded payload");
    assert!(!miss.status.success());
    assert!(miss.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&miss.stderr).lines().next(),
        Some("execute-model: fixture_missing")
    );

    assert!(
        !monitor.join().unwrap(),
        "offline fixture replay opened a socket"
    );
}
