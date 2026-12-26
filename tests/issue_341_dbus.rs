//! Integration tests for GitHub issue #341: typed D-Bus method calls,
//! bus-name waiting, typed notification payload construction, and manifests.

use flow::applets::{
    execute_in_cwd, execute_with_context, AppletErrorKind, ExecutionBudgetExceeded,
    ExecutionContext,
};
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("JSON object")
}

fn manifest_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

#[test]
fn dbus_call_validates_identifiers_and_rejects_hostile_arguments() {
    let dir = tempdir().unwrap();
    let valid_base = json!({
        "bus": "session",
        "destination": "org.freedesktop.Notifications",
        "path": "/org/freedesktop/Notifications",
        "interface": "org.freedesktop.Notifications",
        "method": "GetServerInformation",
        "dry_run": true,
    });
    assert!(execute_in_cwd("dbus.call", &args(valid_base), b"", dir.path()).is_ok());

    for bad in [
        json!({
            "bus": "invalid",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "Ping",
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "--system",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "Ping",
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/bad-hyphen/path",
            "interface": "org.freedesktop.Notifications",
            "method": "Ping",
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications/",
            "interface": "org.freedesktop.Notifications",
            "method": "Ping",
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.bad-iface.Name",
            "method": "Ping",
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "--exec",
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "1BadMethod",
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "Notify",
            "signature": "a{vs}",
            "args": [{}],
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "Notify",
            "signature": "y",
            "args": [300],
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "Notify",
            "signature": "s",
            "args": ["hello\0world"],
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "Notify",
            "signature": "ss",
            "args": ["only-one"],
            "dry_run": true,
        }),
        json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "Ping",
            "dry_run": true,
            "raw": "{\"type\":\"u\",\"data\":[1]}",
        }),
    ] {
        let err = execute_in_cwd("dbus.call", &args(bad.clone()), b"", dir.path())
            .expect_err(&format!("expected rejection for {bad}"));
        assert_eq!(err.kind, AppletErrorKind::Permanent, "{err}");
    }
}

#[test]
fn dbus_call_preserves_flag_like_strings_after_separator_and_parses_json_reply() {
    let dir = tempdir().unwrap();
    let out = execute_in_cwd(
        "dbus.call",
        &args(json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "Notify",
            "signature": "susssasa{sv}i",
            "args": [
                "--app",
                0,
                "--icon=x",
                "--hint=x",
                "-rf",
                ["open", "Open"],
                {"urgency": {"type": "y", "value": 2}, "image-path": {"type": "s", "value": "/tmp/a.png"}},
                -1
            ],
            "timeout_ms": 2500,
            "raw": r#"{"type":"u","data":[77]}"#,
        })),
        b"",
        dir.path(),
    )
    .unwrap();

    assert_eq!(out["dry_run"], false);
    assert_eq!(out["type"], "u");
    assert_eq!(out["data"], json!([77]));

    let argv: Vec<&str> = out["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        &argv[..6],
        &[
            "busctl",
            "--user",
            "--json=short",
            "--timeout=2500ms",
            "call",
            "--",
        ]
    );
    assert!(argv.contains(&"--hint=x"), "{argv:?}");
    assert!(argv.contains(&"-rf"), "{argv:?}");
    assert!(argv.contains(&"--icon=x"), "{argv:?}");

    let bad_reply = execute_in_cwd(
        "dbus.call",
        &args(json!({
            "bus": "session",
            "destination": "org.freedesktop.Notifications",
            "path": "/org/freedesktop/Notifications",
            "interface": "org.freedesktop.Notifications",
            "method": "GetServerInformation",
            "raw": r#"{"type":"not-a-sig!","data":[]}"#,
        })),
        b"",
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(bad_reply.code, "invalid_reply");
}

#[test]
fn dbus_wait_name_handles_dry_run_acquire_timeout_and_cancellation() {
    let dir = tempdir().unwrap();

    let dry = execute_in_cwd(
        "dbus.wait_name",
        &args(json!({
            "bus": "session",
            "name": "org.freedesktop.Notifications",
            "dry_run": true,
        })),
        b"",
        dir.path(),
    )
    .unwrap();
    assert_eq!(dry["status"], "dry_run");
    assert_eq!(dry["acquired"], false);
    assert!(dry["owner"].is_null());

    let acquired = execute_in_cwd(
        "dbus.wait_name",
        &args(json!({
            "bus": "session",
            "name": "org.freedesktop.Notifications",
            "timeout_ms": 500,
            "poll_interval_ms": 10,
            "fixture_owners": [null, "", ":1.42"],
        })),
        b"",
        dir.path(),
    )
    .unwrap();
    assert_eq!(acquired["status"], "acquired");
    assert_eq!(acquired["acquired"], true);
    assert_eq!(acquired["owner"], ":1.42");

    let timed_out = execute_in_cwd(
        "dbus.wait_name",
        &args(json!({
            "bus": "session",
            "name": "org.freedesktop.Notifications",
            "timeout_ms": 50,
            "poll_interval_ms": 10,
            "fixture_owners": [null, null],
        })),
        b"",
        dir.path(),
    )
    .unwrap();
    assert_eq!(timed_out["status"], "timeout");
    assert_eq!(timed_out["acquired"], false);
    assert!(timed_out["owner"].is_null());

    let checks = Cell::new(0usize);
    let cancel = || {
        let count = checks.get() + 1;
        checks.set(count);
        if count >= 2 {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let context = ExecutionContext::new(&cancel);
    let cancelled = execute_with_context(
        "dbus.wait_name",
        &args(json!({
            "bus": "session",
            "name": "org.freedesktop.Notifications",
            "timeout_ms": 5000,
            "poll_interval_ms": 20,
            "fixture_owners": [null, null, null, ":1.99"],
        })),
        b"",
        dir.path(),
        &context,
    )
    .unwrap_err();
    assert_eq!(cancelled.code, "cancelled");
    assert_eq!(cancelled.kind, AppletErrorKind::Cancelled);
}

#[test]
fn notify_payload_encodes_typed_hints_actions_replaces_id_and_click_command() {
    let dir = tempdir().unwrap();
    let payload = execute_in_cwd(
        "notify.send.payload",
        &args(json!({
            "app_name": "--",
            "replaces_id": 19,
            "icon": "dialog-information",
            "summary": "--hint=x",
            "body": "-rf",
            "urgency": "critical",
            "timeout_ms": 4000,
            "hints": {
                "image-path": "/tmp/thumb.png",
                "transient": true,
            },
            "actions": [
                {"key": "open", "label": "Open"},
                {"key": "dismiss", "label": "Dismiss"},
            ],
            "wait_for_action": true,
            "click_command": ["xdg-open", "https://example.com/--flag"],
            "raw": r#"{"type":"u","data":[19]}"#,
        })),
        b"",
        dir.path(),
    )
    .unwrap();

    assert_eq!(payload["signature"], "susssasa{sv}i");
    assert_eq!(payload["replaces_id"], 19);
    assert_eq!(payload["timeout_ms"], 4000);
    assert_eq!(payload["summary"], "--hint=x");
    assert_eq!(payload["body"], "-rf");
    assert_eq!(payload["app_name"], "--");
    assert_eq!(payload["id"], 19);
    assert_eq!(payload["wait_for_action"], true);
    assert_eq!(
        payload["actions"],
        json!(["open", "Open", "dismiss", "Dismiss"])
    );
    assert_eq!(
        payload["hints"]["urgency"],
        json!({"type": "y", "value": 2})
    );
    assert_eq!(
        payload["hints"]["image-path"],
        json!({"type": "s", "value": "/tmp/thumb.png"})
    );
    assert_eq!(
        payload["hints"]["transient"],
        json!({"type": "b", "value": true})
    );
    assert_eq!(
        payload["hints"]["x-execute-exec-argv"],
        json!({"type": "s", "value": r#"["xdg-open","https://example.com/--flag"]"#})
    );

    // Reject conflicting urgency or replaces_id aliases and wrong hint types.
    for bad in [
        json!({
            "summary": "x",
            "urgency": "low",
            "hints": {"urgency": {"type": "y", "value": 2}},
        }),
        json!({
            "summary": "x",
            "hints": {"urgency": {"type": "s", "value": "critical"}},
        }),
        json!({
            "summary": "x",
            "replaces_id": 1,
            "replace_id": 2,
        }),
        json!({
            "summary": "x",
            "actions": [
                {"key": "dup", "label": "One"},
                {"key": "dup", "label": "Two"},
            ],
        }),
    ] {
        let err = execute_in_cwd("notify.send.payload", &args(bad.clone()), b"", dir.path())
            .expect_err(&format!("expected rejection for {bad}"));
        assert_eq!(err.kind, AppletErrorKind::Permanent, "{err}");
    }
}

#[test]
fn issue_341_manifests_validate_and_match_contract_schemas() {
    let files = [
        "core.dbus_call.json",
        "core.dbus_wait_name.json",
        "core.notify_send.json",
    ];
    let sources: Vec<String> = files
        .iter()
        .map(|name| fs::read_to_string(manifest_dir().join(name)).unwrap())
        .collect();
    let registry = Registry::from_sources(&sources).expect("manifests must parse and validate");
    assert_eq!(registry.manifests().unwrap().len(), 3);

    for (file, raw) in files.iter().zip(&sources) {
        let doc: Value = serde_json::from_str(raw).unwrap();
        let params: BTreeSet<&str> = doc["parameters"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let inputs: BTreeSet<&str> = doc["contract"]["ports"]["inputs"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            params, inputs,
            "{file}: parameters must match ports.inputs 1:1"
        );

        for (name, spec) in doc["parameters"].as_object().unwrap() {
            assert_ne!(
                spec["type"].as_str(),
                Some("text"),
                "{file}.{name}: parameters must use \"string\", not \"text\""
            );
            assert!(
                spec["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "{file}.{name}: missing parameter description"
            );
        }

        assert!(
            doc["phrases"].as_array().is_some_and(|p| !p.is_empty()),
            "{file}: missing phrases"
        );
        assert_eq!(
            doc["examples"].as_array().map(Vec::len),
            Some(1),
            "{file}: expected exactly 1 example"
        );

        if let Some(output) = doc["contract"]["output"].as_object() {
            if let Some(port_schema) = doc
                .pointer("/contract/ports/outputs/value/schema")
                .and_then(Value::as_object)
            {
                let mut expected = output.clone();
                expected.remove("encoding");
                assert_eq!(
                    &expected, port_schema,
                    "{file}: contract.output must match ports.outputs.value.schema"
                );
            }
        }
    }

    // Verify notify.send backwards compatibility for legacy parameters.
    let notify: Value = serde_json::from_str(
        &fs::read_to_string(manifest_dir().join("core.notify_send.json")).unwrap(),
    )
    .unwrap();
    for legacy in [
        "summary",
        "body",
        "urgency",
        "icon",
        "expire_ms",
        "app_name",
        "replace_id",
        "action_1",
        "action_2",
        "action_3",
        "flags",
    ] {
        assert!(
            notify["parameters"].get(legacy).is_some(),
            "notify.send missing legacy parameter {legacy}"
        );
    }
    assert_eq!(
        notify["parameters"]["urgency"]["enum"],
        json!(["low", "normal", "critical"])
    );
}
