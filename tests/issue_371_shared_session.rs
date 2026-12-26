#![cfg(feature = "desktop")]
//! Issue #371: many applets multiplex over one renderer protocol session.
//!
//! In-memory protocol test only. It negotiates once, instantiates 50 applets
//! through the same `RendererProtocol`, accepts one event batch whose events
//! belong to distinct applets under a single cursor, and replays every widget
//! after a restart. It spawns nothing and does not certify QML execution.

use flow::contracts::{OutputType, ValueSchema};
use flow::desktop::{
    EventDisposition, ProtocolRange, RendererCommand, RendererEvent, RendererProtocol,
    RendererReply, RendererRequest, RendererResponse, WidgetContract, DEFAULT_MAX_FRAME_BYTES,
    DEFAULT_MAX_QUEUED_EVENTS, DEFAULT_MAX_WIDGETS, RENDERER_PROTOCOL, RENDERER_PROTOCOL_VERSION,
};
use flow::graph::PortSchema;
use serde_json::json;
use std::collections::BTreeMap;

const APPLETS: usize = 50;
const SESSION: &str = "shared-session-test";

fn leaf(kind: OutputType) -> ValueSchema {
    ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind,
        nullable: false,
        enum_values: None,
        single_line: false,
        minimum: None,
        items: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        pattern: None,
    }
}

fn button_contract() -> WidgetContract {
    let properties = ValueSchema {
        fields: BTreeMap::from([
            ("text".to_owned(), leaf(OutputType::Text)),
            ("enabled".to_owned(), leaf(OutputType::Boolean)),
        ]),
        required: vec!["text".to_owned(), "enabled".to_owned()],
        ..leaf(OutputType::Record)
    };
    WidgetContract {
        component: "button".into(),
        properties: PortSchema::single(properties),
        signals: BTreeMap::from([(
            "clicked".into(),
            PortSchema::events(leaf(OutputType::Record)),
        )]),
    }
}

fn reply(request: &RendererRequest, body: RendererReply) -> RendererResponse {
    RendererResponse {
        protocol: RENDERER_PROTOCOL.into(),
        version: RENDERER_PROTOCOL_VERSION,
        request_id: request.request_id,
        session_id: request.session_id.clone(),
        generation: request.generation,
        revision: request.revision,
        body,
    }
}

fn negotiate(protocol: &mut RendererProtocol) {
    let request = protocol.negotiation_request().unwrap();
    let response = reply(
        &request,
        RendererReply::Negotiated {
            renderer: "synthetic-shared-session-peer".into(),
            supported: ProtocolRange::new(RENDERER_PROTOCOL_VERSION, RENDERER_PROTOCOL_VERSION)
                .unwrap(),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            max_widgets: DEFAULT_MAX_WIDGETS,
            max_queued_events: DEFAULT_MAX_QUEUED_EVENTS,
        },
    );
    protocol.accept_negotiation(&request, &response).unwrap();
}

fn applet_id(index: usize) -> String {
    format!("applet_{index:02}")
}

fn new_session() -> RendererProtocol {
    let mut protocol = RendererProtocol::new(
        SESSION,
        ProtocolRange::new(RENDERER_PROTOCOL_VERSION, RENDERER_PROTOCOL_VERSION).unwrap(),
    )
    .unwrap();
    negotiate(&mut protocol);
    protocol
}

fn instantiate_all(protocol: &mut RendererProtocol) {
    for index in 0..APPLETS {
        let create = protocol
            .instantiate_request(
                applet_id(index),
                "main",
                button_contract(),
                json!({"text": format!("item {index}"), "enabled": true}),
            )
            .unwrap();
        assert_eq!(create.session_id, SESSION);
        protocol
            .accept_applied(&create, &reply(&create, RendererReply::Applied))
            .unwrap();
    }
}

#[test]
fn fifty_applets_share_one_negotiated_session() {
    let mut protocol = new_session();
    let generation = protocol.generation();
    instantiate_all(&mut protocol);
    assert_eq!(protocol.widget_count(), APPLETS);
    assert_eq!(protocol.generation(), generation);
}

#[test]
fn one_batch_routes_events_from_many_applets_and_restart_replays_all() {
    let mut protocol = new_session();
    instantiate_all(&mut protocol);

    // One poll, one cursor. Each click is validated against its own applet's
    // widget, so the batch is accepted as a whole and the cursor lands on 50.
    let poll = protocol.poll_request(APPLETS).unwrap();
    let generation = protocol.generation();
    // Applet i was created at revision i + 1, so its clicks cite that revision.
    let events: Vec<RendererEvent> = (0..APPLETS)
        .map(|index| RendererEvent {
            cursor: index as u64 + 1,
            applet_id: applet_id(index),
            widget_id: "main".into(),
            signal: "clicked".into(),
            generation,
            source_revision: index as u64 + 1,
            payload: json!({}),
        })
        .collect();
    let batch = reply(
        &poll,
        RendererReply::EventBatch {
            events: events.clone(),
            next_cursor: APPLETS as u64,
            oldest_cursor: 1,
            overflow: false,
        },
    );
    let (accepted, next_cursor) = protocol.accept_event_batch(&poll, &batch).unwrap();
    assert_eq!(accepted.len(), APPLETS);
    assert_eq!(next_cursor, APPLETS as u64);
    assert_eq!(accepted[7].applet_id, applet_id(7));

    // Restart: a new generation negotiates once and replays every applet in order.
    protocol.begin_restart().unwrap();
    negotiate(&mut protocol);
    let replay = protocol.replay_requests().unwrap();
    assert_eq!(replay.len(), APPLETS);
    for (index, request) in replay.iter().enumerate() {
        let RendererCommand::Instantiate { applet_id: id, .. } = &request.body else {
            panic!("replay must be instantiate requests");
        };
        assert_eq!(id, &applet_id(index));
        assert_eq!(request.session_id, SESSION);
        protocol
            .accept_applied(request, &reply(request, RendererReply::Applied))
            .unwrap();
    }
    assert_eq!(protocol.widget_count(), APPLETS);

    // Events from the previous generation are dropped as stale, not replayed.
    let stale = &events[0];
    assert_eq!(
        protocol.accept_event(stale).unwrap().0,
        EventDisposition::StaleGeneration
    );
}

#[cfg(unix)]
fn text_contract() -> WidgetContract {
    let properties = ValueSchema {
        fields: BTreeMap::from([("text".to_owned(), leaf(OutputType::Text))]),
        required: vec!["text".to_owned()],
        ..leaf(OutputType::Record)
    };
    WidgetContract {
        component: "text".into(),
        properties: PortSchema::single(properties),
        signals: BTreeMap::new(),
    }
}

#[cfg(unix)]
struct MockRendererHarness {
    _tempdir: tempfile::TempDir,
    launcher: std::path::PathBuf,
    config: std::path::PathBuf,
    state_dir: std::path::PathBuf,
}

#[cfg(unix)]
impl MockRendererHarness {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;

        let tempdir = tempfile::tempdir().unwrap();
        let state_dir = tempdir.path().join("state");
        std::fs::create_dir(&state_dir).unwrap();
        let script = tempdir.path().join("mock_renderer.py");
        let launcher = tempdir.path().join("mock-qs");
        let config = tempdir.path().join("dummy.qml");
        std::fs::write(&config, "// not evaluated by this process mock\n").unwrap();
        std::fs::write(&script, MOCK_RENDERER_SCRIPT).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            &launcher,
            format!(
                "#!/bin/sh\nexec python3 '{}' '{}' \"$@\"\n",
                script.display(),
                state_dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            _tempdir: tempdir,
            launcher,
            config,
            state_dir,
        }
    }

    fn session(&self, session_id: &str) -> flow::desktop::SharedQuickShellSession {
        let registry = flow::manifest::Registry::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests"),
        )
        .unwrap();
        flow::desktop::SharedQuickShellSession::new(
            &self.launcher,
            &self.config,
            session_id,
            ProtocolRange::new(RENDERER_PROTOCOL_VERSION, RENDERER_PROTOCOL_VERSION).unwrap(),
            registry,
        )
        .unwrap()
    }

    fn read_state(&self) -> serde_json::Value {
        let lock_path = self.state_dir.join("state.lock");
        let state_path = self.state_dir.join("state.json");
        let output = std::process::Command::new("python3")
            .args([
                "-c",
                "import fcntl, sys\nwith open(sys.argv[1], 'a+') as lf:\n    fcntl.flock(lf, fcntl.LOCK_SH)\n    with open(sys.argv[2], 'r') as sf:\n        sys.stdout.write(sf.read())\n",
                lock_path.to_str().unwrap(),
                state_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "reading mock state failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn wait_for_spawn_count(&self, expected: usize) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if self.state_dir.join("state.json").exists() {
                let state = self.read_state();
                let count = state["spawns"].as_array().map_or(0, Vec::len);
                if count >= expected {
                    return state;
                }
            }
            if std::time::Instant::now() >= deadline {
                panic!("timed out waiting for mock renderer spawn count {expected}");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn inject_signal(
        &self,
        applet_id: &str,
        widget_id: &str,
        signal: &str,
        payload: serde_json::Value,
    ) {
        let lock_path = self.state_dir.join("state.lock");
        let signals_path = self.state_dir.join("pending_signals.jsonl");
        let line = serde_json::to_string(&json!({
            "applet_id": applet_id,
            "widget_id": widget_id,
            "signal": signal,
            "payload": payload,
        }))
        .unwrap();
        let status = std::process::Command::new("python3")
            .args([
                "-c",
                "import fcntl, sys\nwith open(sys.argv[1], 'a+') as lf:\n    fcntl.flock(lf, fcntl.LOCK_EX)\n    with open(sys.argv[2], 'a') as sf:\n        sf.write(sys.argv[3] + '\\n')\n",
                lock_path.to_str().unwrap(),
                signals_path.to_str().unwrap(),
                &line,
            ])
            .status()
            .unwrap();
        assert!(status.success(), "injecting mock signal failed");
    }

    fn kill_pid(pid: u64) {
        let status = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "failed to kill mock renderer pid {pid}");
    }
}

#[cfg(unix)]
const MOCK_RENDERER_SCRIPT: &str = r#"#!/usr/bin/env python3
"""Stateful multi-widget protocol peer for issue #371 tests."""

import fcntl
import json
import os
import sys
import time


DEFAULT_STATE = {
    "spawns": [],
    "session_id": "",
    "generation": 0,
    "revision": 0,
    "negotiated_version": 0,
    "widgets": {},
    "events": [],
    "next_event_cursor": 1,
    "history": [],
}


def load_state(state_path):
    if not os.path.exists(state_path):
        return json.loads(json.dumps(DEFAULT_STATE))
    with open(state_path, "r") as handle:
        return json.load(handle)


def save_state(state_path, state):
    tmp_path = state_path + ".tmp"
    with open(tmp_path, "w") as handle:
        json.dump(state, handle)
    os.replace(tmp_path, state_path)


def widget_key(applet_id, widget_id):
    return f"{applet_id}::{widget_id}"


def main():
    state_dir = sys.argv[1]
    arguments = sys.argv[2:]
    lock_path = os.path.join(state_dir, "state.lock")
    state_path = os.path.join(state_dir, "state.json")
    signals_path = os.path.join(state_dir, "pending_signals.jsonl")

    if arguments[:1] == ["--path"]:
        with open(lock_path, "a+") as lock_file:
            fcntl.flock(lock_file, fcntl.LOCK_EX)
            state = load_state(state_path)
            state["spawns"].append({"pid": os.getpid(), "config": arguments[1] if len(arguments) > 1 else ""})
            save_state(state_path, state)
        while True:
            time.sleep(1)

    if len(arguments) != 5 or arguments[:2] != ["ipc", "call"] or arguments[3] != "request":
        return 2

    request = json.loads(arguments[4])
    body = request["body"]
    kind = body["kind"]

    with open(lock_path, "a+") as lock_file:
        fcntl.flock(lock_file, fcntl.LOCK_EX)
        state = load_state(state_path)
        version = state["negotiated_version"] or 1

        if kind == "negotiate":
            next_session = request["session_id"]
            next_generation = request["generation"]
            if state["session_id"] != next_session or state["generation"] != next_generation:
                state["widgets"] = {}
                state["events"] = []
                state["next_event_cursor"] = 1
                state["revision"] = 0
                if os.path.exists(signals_path):
                    os.remove(signals_path)
            state["session_id"] = next_session
            state["generation"] = next_generation
            state["negotiated_version"] = 1
            version = 1
            reply = {
                "kind": "negotiated",
                "renderer": "issue-371-stateful-mock",
                "supported": body["supported"],
                "max_frame_bytes": body["max_frame_bytes"],
                "max_widgets": body["max_widgets"],
                "max_queued_events": body["max_queued_events"],
            }
        elif kind == "instantiate":
            key = widget_key(body["applet_id"], body["widget_id"])
            if key in state["widgets"]:
                reply = {"kind": "error", "code": "duplicate_widget", "message": "already active"}
            else:
                state["widgets"][key] = {
                    "applet_id": body["applet_id"],
                    "widget_id": body["widget_id"],
                    "properties": body["properties"],
                    "revision": request["revision"],
                }
                state["revision"] = request["revision"]
                state["history"].append({
                    "generation": request["generation"],
                    "kind": "instantiate",
                    "applet_id": body["applet_id"],
                    "widget_id": body["widget_id"],
                    "properties": body["properties"],
                    "revision": request["revision"],
                })
                reply = {"kind": "applied"}
        elif kind == "patch":
            key = widget_key(body["applet_id"], body["widget_id"])
            widget = state["widgets"].get(key)
            if widget is None:
                reply = {"kind": "error", "code": "unknown_widget", "message": "not active"}
            else:
                merged = dict(widget["properties"])
                merged.update(body["properties"])
                widget["properties"] = merged
                widget["revision"] = request["revision"]
                state["revision"] = request["revision"]
                state["history"].append({
                    "generation": request["generation"],
                    "kind": "patch",
                    "applet_id": body["applet_id"],
                    "widget_id": body["widget_id"],
                    "properties": merged,
                    "revision": request["revision"],
                })
                reply = {"kind": "applied"}
        elif kind == "destroy":
            key = widget_key(body["applet_id"], body["widget_id"])
            if key not in state["widgets"]:
                reply = {"kind": "error", "code": "unknown_widget", "message": "not active"}
            else:
                del state["widgets"][key]
                state["revision"] = request["revision"]
                state["history"].append({
                    "generation": request["generation"],
                    "kind": "destroy",
                    "applet_id": body["applet_id"],
                    "widget_id": body["widget_id"],
                    "properties": None,
                    "revision": request["revision"],
                })
                reply = {"kind": "applied"}
        elif kind == "poll_events":
            if os.path.exists(signals_path):
                with open(signals_path, "r") as sig_file:
                    lines = [line.strip() for line in sig_file if line.strip()]
                os.remove(signals_path)
                for line in lines:
                    item = json.loads(line)
                    key = widget_key(item["applet_id"], item["widget_id"])
                    widget = state["widgets"].get(key)
                    if widget is None:
                        continue
                    cursor = state["next_event_cursor"]
                    state["next_event_cursor"] = cursor + 1
                    state["events"].append({
                        "cursor": cursor,
                        "applet_id": item["applet_id"],
                        "widget_id": item["widget_id"],
                        "signal": item["signal"],
                        "generation": state["generation"],
                        "source_revision": widget["revision"],
                        "payload": item.get("payload", {}),
                    })
            after_cursor = body["after_cursor"]
            limit = body["limit"]
            oldest = state["events"][0]["cursor"] if state["events"] else state["next_event_cursor"]
            batch = [ev for ev in state["events"] if ev["cursor"] > after_cursor][:limit]
            next_cursor = batch[-1]["cursor"] if batch else after_cursor
            reply = {
                "kind": "event_batch",
                "events": batch,
                "next_cursor": next_cursor,
                "oldest_cursor": oldest,
                "overflow": False,
            }
        elif kind == "ack_events":
            through = body["through_cursor"]
            state["events"] = [ev for ev in state["events"] if ev["cursor"] > through]
            reply = {"kind": "applied"}
        else:
            reply = {"kind": "error", "code": "unknown_command", "message": kind}

        save_state(state_path, state)

    response = {
        "protocol": request["protocol"],
        "version": version,
        "request_id": request["request_id"],
        "session_id": request["session_id"],
        "generation": request["generation"],
        "revision": request["revision"],
        "body": reply,
    }
    sys.stdout.write(json.dumps(response, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
"#;

#[cfg(unix)]
#[test]
fn shared_session_multiplexes_widgets_routes_signals_detaches_and_tears_down_last() {
    let harness = MockRendererHarness::new();
    let session = harness.session("issue-371-mux");

    // Register 6 widgets (buttons + text) over ONE shared mock renderer process.
    for index in 0..5 {
        session
            .register_widget(
                &applet_id(index),
                "main",
                button_contract(),
                json!({"text": format!("btn {index}"), "enabled": true}),
            )
            .unwrap();
    }
    session
        .register_widget(
            &applet_id(5),
            "main",
            text_contract(),
            json!({"text": "status line"}),
        )
        .unwrap();

    assert_eq!(session.spawn_count().unwrap(), 1);
    assert_eq!(session.restart_count().unwrap(), 0);
    assert_eq!(session.widget_count().unwrap(), 6);
    assert!(session.is_running().unwrap());
    assert_eq!(session.generation().unwrap(), Some(1));
    let state = harness.wait_for_spawn_count(1);
    assert_eq!(state["spawns"].as_array().unwrap().len(), 1);

    // Interleaved signals share one event cursor but route independently per widget.
    harness.inject_signal(&applet_id(2), "main", "clicked", json!({}));
    harness.inject_signal(&applet_id(0), "main", "clicked", json!({}));
    harness.inject_signal(&applet_id(4), "main", "clicked", json!({}));
    harness.inject_signal(&applet_id(2), "main", "clicked", json!({}));

    let ev0 = session.poll_events_for(&applet_id(0), "main", 8).unwrap();
    assert_eq!(ev0.len(), 1);
    assert_eq!(ev0[0].applet_id, applet_id(0));
    assert_eq!(ev0[0].signal, "clicked");

    assert!(session
        .poll_events_for(&applet_id(1), "main", 8)
        .unwrap()
        .is_empty());

    let ev2 = session.poll_events_for(&applet_id(2), "main", 8).unwrap();
    assert_eq!(ev2.len(), 2);
    assert!(ev2.iter().all(|event| event.applet_id == applet_id(2)));
    assert!(ev2[0].cursor < ev2[1].cursor);

    let ev4 = session.poll_events_for(&applet_id(4), "main", 8).unwrap();
    assert_eq!(ev4.len(), 1);
    assert_eq!(ev4[0].applet_id, applet_id(4));

    assert!(session
        .poll_events_for(&applet_id(2), "main", 8)
        .unwrap()
        .is_empty());

    // Patching one widget drops only its own stale queued events; siblings keep theirs.
    harness.inject_signal(&applet_id(2), "main", "clicked", json!({}));
    harness.inject_signal(&applet_id(4), "main", "clicked", json!({}));
    assert!(session
        .poll_events_for(&applet_id(0), "main", 8)
        .unwrap()
        .is_empty());
    session
        .patch_widget(&applet_id(2), "main", json!({"text": "btn 2 updated"}))
        .unwrap();
    assert!(session
        .poll_events_for(&applet_id(2), "main", 8)
        .unwrap()
        .is_empty());
    let sibling_ev = session.poll_events_for(&applet_id(4), "main", 8).unwrap();
    assert_eq!(sibling_ev.len(), 1);
    assert_eq!(sibling_ev[0].applet_id, applet_id(4));

    // Detaching one widget leaves all siblings alive and keeps the single process running.
    session.unregister_widget(&applet_id(1), "main").unwrap();
    assert!(session.is_running().unwrap());
    assert_eq!(session.spawn_count().unwrap(), 1);
    assert_eq!(session.widget_count().unwrap(), 5);
    assert!(!session.has_widget(&applet_id(1), "main").unwrap());
    session.unregister_widget(&applet_id(1), "main").unwrap();
    assert!(session
        .patch_widget(&applet_id(1), "main", json!({"text": "gone"}))
        .is_err());
    assert!(session.poll_events_for(&applet_id(1), "main", 4).is_err());

    // Sibling widgets remain functional after single-widget detach.
    session
        .patch_widget(&applet_id(5), "main", json!({"text": "still alive"}))
        .unwrap();
    harness.inject_signal(&applet_id(3), "main", "clicked", json!({}));
    let ev3 = session.poll_events_for(&applet_id(3), "main", 8).unwrap();
    assert_eq!(ev3.len(), 1);
    assert_eq!(ev3[0].applet_id, applet_id(3));

    // Teardown happens only when the LAST widget detaches.
    for index in [0, 2, 3, 4] {
        session
            .unregister_widget(&applet_id(index), "main")
            .unwrap();
        assert!(session.is_running().unwrap());
    }
    session.unregister_widget(&applet_id(5), "main").unwrap();
    assert_eq!(session.widget_count().unwrap(), 0);
    assert!(!session.is_running().unwrap());
    assert_eq!(session.spawn_count().unwrap(), 1);
    assert_eq!(harness.read_state()["spawns"].as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn shared_session_recovers_from_crash_and_reload_replaying_only_live_widgets() {
    let harness = MockRendererHarness::new();
    let session = harness.session("issue-371-recover");

    for index in 0..5 {
        session
            .register_widget(
                &applet_id(index),
                "main",
                button_contract(),
                json!({"text": format!("initial {index}"), "enabled": true}),
            )
            .unwrap();
    }
    session
        .patch_widget(
            &applet_id(0),
            "main",
            json!({"text": "alpha v2", "enabled": false}),
        )
        .unwrap();
    session
        .patch_widget(&applet_id(3), "main", json!({"text": "delta v2"}))
        .unwrap();
    // Detached widget must not be resurrected on crash recovery or reload.
    session.unregister_widget(&applet_id(2), "main").unwrap();

    let state_before = harness.wait_for_spawn_count(1);
    let first_pid = state_before["spawns"][0]["pid"].as_u64().unwrap();
    assert_eq!(session.spawn_count().unwrap(), 1);

    // Simulate renderer crash with SIGKILL and wait until reaped.
    MockRendererHarness::kill_pid(first_pid);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while session.is_running().unwrap() {
        assert!(
            std::time::Instant::now() < deadline,
            "killed mock renderer process was not detected as exited"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Next operation restarts ONE replacement renderer and replays all 4 live widgets.
    assert!(session
        .poll_events_for(&applet_id(0), "main", 8)
        .unwrap()
        .is_empty());
    assert_eq!(session.spawn_count().unwrap(), 2);
    assert_eq!(session.restart_count().unwrap(), 1);
    assert_eq!(session.generation().unwrap(), Some(2));
    assert!(session.is_running().unwrap());

    let state_after_crash = harness.wait_for_spawn_count(2);
    assert_eq!(state_after_crash["spawns"].as_array().unwrap().len(), 2);
    let gen2_instantiates: Vec<&serde_json::Value> = state_after_crash["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["generation"] == 2 && entry["kind"] == "instantiate")
        .collect();
    let gen2_ids: Vec<&str> = gen2_instantiates
        .iter()
        .map(|entry| entry["applet_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        gen2_ids,
        vec!["applet_00", "applet_01", "applet_03", "applet_04"]
    );
    assert_eq!(
        gen2_instantiates[0]["properties"],
        json!({"text": "alpha v2", "enabled": false})
    );
    assert_eq!(
        gen2_instantiates[2]["properties"],
        json!({"text": "delta v2", "enabled": true})
    );

    // Sibling poll does not trigger an extra restart.
    assert!(session
        .poll_events_for(&applet_id(4), "main", 8)
        .unwrap()
        .is_empty());
    assert_eq!(session.spawn_count().unwrap(), 2);
    assert_eq!(session.restart_count().unwrap(), 1);

    // Signals after recovery use the new generation and replayed revision.
    harness.inject_signal(&applet_id(3), "main", "clicked", json!({}));
    let post_crash = session.poll_events_for(&applet_id(3), "main", 8).unwrap();
    assert_eq!(post_crash.len(), 1);
    assert_eq!(post_crash[0].generation, 2);
    assert_eq!(
        post_crash[0].source_revision,
        session
            .widget_revision(&applet_id(3), "main")
            .unwrap()
            .unwrap()
    );

    // Explicit renderer reload also replays only the 4 live widgets under generation 3.
    session.restart().unwrap();
    assert_eq!(session.generation().unwrap(), Some(3));
    assert_eq!(session.restart_count().unwrap(), 2);
    assert_eq!(session.spawn_count().unwrap(), 3);
    let state_after_reload = harness.wait_for_spawn_count(3);
    let gen3_ids: Vec<&str> = state_after_reload["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["generation"] == 3 && entry["kind"] == "instantiate")
        .map(|entry| entry["applet_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        gen3_ids,
        vec!["applet_00", "applet_01", "applet_03", "applet_04"]
    );

    // Explicit close terminates even with widgets still registered.
    session.close();
    assert!(session.is_closed().unwrap());
    assert!(!session.is_running().unwrap());
    assert_eq!(session.widget_count().unwrap(), 0);
    assert!(session
        .register_widget(
            "late_applet",
            "main",
            text_contract(),
            json!({"text": "rejected"}),
        )
        .is_err());
}

#[cfg(unix)]
#[test]
fn shared_session_concurrent_registration_spawns_once() {
    let harness = MockRendererHarness::new();
    let session = std::sync::Arc::new(harness.session("issue-371-concurrent"));

    let mut handles = Vec::new();
    for index in 0..8 {
        let shared = std::sync::Arc::clone(&session);
        handles.push(std::thread::spawn(move || {
            shared
                .register_widget(
                    &applet_id(index),
                    "main",
                    button_contract(),
                    json!({"text": format!("worker {index}"), "enabled": true}),
                )
                .unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    assert_eq!(session.widget_count().unwrap(), 8);
    assert_eq!(session.spawn_count().unwrap(), 1);
    assert_eq!(session.restart_count().unwrap(), 0);
    assert!(session.is_running().unwrap());
    assert_eq!(
        harness.wait_for_spawn_count(1)["spawns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    session.close();
    assert!(!session.is_running().unwrap());
}
