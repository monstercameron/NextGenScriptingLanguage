//! Issue #329: typed event-source contracts, decoders, supervision, and schema conformance.

use flow::event_source::{
    parse_dbus_monitor_line, parse_fs_watch_event, parse_nmcli_monitor_line,
    parse_pipewire_event_json, parse_systemd_journal_json, parse_udevadm_monitor_stanza,
    BackoffPolicy, CoalescePolicy, DbusDecoder, EventSourceContract, EventSourceKind,
    FsWatchDecoder, FsWatchKind, LifecycleEvent, NetworkManagerDecoder, PipeWireDecoder,
    ProducerState, SessionOutcome, SupervisedProducer, SupervisionPolicy, SystemdDecoder,
    TypedEvent, UdevDecoder, EVENT_SOURCE_PROTOCOL,
};
use serde_json::{json, Value};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

// --- Minimal JSON Schema Draft 2020-12 checker (matching tests/agent_schemas.rs) ---

fn load_schema(relative: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("parsing {}: {error}", path.display()))
}

fn matches_type(instance: &Value, kind: &str) -> bool {
    match kind {
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "integer" => instance.is_i64() || instance.is_u64(),
        "number" => instance.is_number(),
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        _ => false,
    }
}

fn violations(schema: &Value, instance: &Value, path: &str, errors: &mut Vec<String>) {
    violations_inner(schema, schema, instance, path, errors);
}

fn violations_inner(
    root: &Value,
    schema: &Value,
    instance: &Value,
    path: &str,
    errors: &mut Vec<String>,
) {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let target = root
            .pointer(reference.strip_prefix('#').expect("local schema reference"))
            .expect("valid schema reference");
        violations_inner(root, target, instance, path, errors);
    }
    if let Some(branches) = schema.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            violations_inner(root, branch, instance, path, errors);
        }
    }
    if let Some(condition) = schema.get("if") {
        let mut conditional_errors = Vec::new();
        violations_inner(root, condition, instance, path, &mut conditional_errors);
        if conditional_errors.is_empty() {
            if let Some(then) = schema.get("then") {
                violations_inner(root, then, instance, path, errors);
            }
        } else if let Some(otherwise) = schema.get("else") {
            violations_inner(root, otherwise, instance, path, errors);
        }
    }
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let matching = branches
            .iter()
            .filter(|branch| {
                let mut branch_errors = Vec::new();
                violations_inner(root, branch, instance, path, &mut branch_errors);
                branch_errors.is_empty()
            })
            .count();
        if matching != 1 {
            errors.push(format!(
                "{path}: matches {matching} oneOf branches, expected exactly 1"
            ));
        }
    }
    if let Some(constant) = schema.get("const") {
        if constant != instance {
            errors.push(format!("{path}: expected {constant}"));
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(instance) {
            errors.push(format!("{path}: {instance} is not an allowed value"));
        }
    }
    if let Some(kind) = schema.get("type") {
        let kinds: Vec<&str> = match kind {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !kinds.iter().any(|name| matches_type(instance, name)) {
            errors.push(format!("{path}: expected type {kind}"));
            return;
        }
    }
    if let (Some(min_len), Some(text)) = (
        schema.get("minLength").and_then(Value::as_u64),
        instance.as_str(),
    ) {
        if (text.chars().count() as u64) < min_len {
            errors.push(format!("{path}: string length is below {min_len}"));
        }
    }
    if let (Some(minimum), Some(number)) = (
        schema.get("minimum").and_then(Value::as_f64),
        instance.as_f64(),
    ) {
        if number < minimum {
            errors.push(format!("{path}: {number} is below {minimum}"));
        }
    }
    if let (Some(maximum), Some(number)) = (
        schema.get("maximum").and_then(Value::as_f64),
        instance.as_f64(),
    ) {
        if number > maximum {
            errors.push(format!("{path}: {number} is above {maximum}"));
        }
    }
    match instance {
        Value::Object(map) => {
            for name in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(name) = name.as_str() {
                    if !map.contains_key(name) {
                        errors.push(format!("{path}: missing required property {name}"));
                    }
                }
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            let closed = schema.get("additionalProperties") == Some(&Value::Bool(false));
            for (key, value) in map {
                match properties.and_then(|known| known.get(key)) {
                    Some(sub) => {
                        violations_inner(root, sub, value, &format!("{path}/{key}"), errors)
                    }
                    None if closed => errors.push(format!("{path}: unexpected property {key}")),
                    None => {
                        if let Some(sub) =
                            schema.get("additionalProperties").filter(|s| s.is_object())
                        {
                            violations_inner(root, sub, value, &format!("{path}/{key}"), errors);
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    violations_inner(root, item_schema, item, &format!("{path}/{index}"), errors);
                }
            }
        }
        _ => {}
    }
}

fn assert_conforms(schema: &Value, instance: &Value) {
    let mut errors = Vec::new();
    violations(schema, instance, "", &mut errors);
    assert!(
        errors.is_empty(),
        "schema rejected document: {errors:#?}\n{instance:#}"
    );
}

fn assert_rejects(schema: &Value, damaged: &Value) {
    let mut errors = Vec::new();
    violations(schema, damaged, "", &mut errors);
    assert!(
        !errors.is_empty(),
        "schema accepted damaged document: {damaged:#}"
    );
}

// --- Decoders ---------------------------------------------------------------

#[test]
fn dbus_parser_and_multiline_decoder() {
    let line = "signal time=1700000000.123456 sender=:1.42 -> destination=(null destination) serial=123 path=/org/freedesktop/NetworkManager; interface=org.freedesktop.NetworkManager; member=StateChanged";
    let signal = parse_dbus_monitor_line(line).unwrap();
    assert_eq!(signal.interface, "org.freedesktop.NetworkManager");
    assert_eq!(signal.member, "StateChanged");
    assert_eq!(signal.path, "/org/freedesktop/NetworkManager");
    assert_eq!(signal.sender.as_deref(), Some(":1.42"));
    assert!(signal.args.is_empty());

    let inline = "signal sender=(null sender) path=/org/example; interface=org.example.Iface; member=Updated string \"ok\" uint32 7 boolean true";
    let inline_signal = parse_dbus_monitor_line(inline).unwrap();
    assert_eq!(inline_signal.sender, None);
    assert_eq!(inline_signal.args, vec![json!("ok"), json!(7), json!(true)]);

    let mut decoder = DbusDecoder::new("session-bus");
    assert_eq!(decoder.decode_line(line, 1000).unwrap(), None);
    assert_eq!(
        decoder
            .decode_line("   string \"org.freedesktop.NetworkManager\"", 1000)
            .unwrap(),
        None
    );
    assert_eq!(decoder.decode_line("   uint32 70", 1000).unwrap(), None);
    let event = decoder.decode_line("", 1000).unwrap().unwrap();
    assert_eq!(event.protocol, EVENT_SOURCE_PROTOCOL);
    assert_eq!(event.kind, EventSourceKind::Dbus);
    assert_eq!(event.source, "session-bus");
    assert_eq!(event.topic, "org.freedesktop.NetworkManager.StateChanged");
    assert_eq!(event.sequence, 1);
    assert_eq!(
        event.payload["args"],
        json!(["org.freedesktop.NetworkManager", 70])
    );

    assert!(parse_dbus_monitor_line("method call sender=:1.1 path=/").is_err());
    assert!(parse_dbus_monitor_line("signal sender=:1.1 path=/only/path").is_err());
    assert!(decoder.decode_line("garbage without prefix", 1001).is_err());
}

#[test]
fn udev_parser_and_decoder() {
    let stanza = "\
UDEV  [1234.567890] change   /devices/pci0000:00/0000:00:02.0/drm/card0 (drm)
ACTION=change
DEVPATH=/devices/pci0000:00/0000:00:02.0/drm/card0
SUBSYSTEM=drm
HOTPLUG=1
";
    let parsed = parse_udevadm_monitor_stanza(stanza).unwrap();
    assert_eq!(parsed.action, "change");
    assert_eq!(parsed.subsystem, "drm");
    assert_eq!(
        parsed.properties.get("HOTPLUG").map(String::as_str),
        Some("1")
    );

    let mut decoder = UdevDecoder::new("udev-netlink");
    let event = decoder.decode_stanza(stanza, 2000).unwrap();
    assert_eq!(event.kind, EventSourceKind::Udev);
    assert_eq!(event.topic, "drm.change");
    assert_eq!(event.sequence, 1);
    assert_eq!(event.payload["properties"]["HOTPLUG"], json!("1"));

    assert!(parse_udevadm_monitor_stanza("   \n\n").is_err());
    assert!(parse_udevadm_monitor_stanza("ACTION=add\nSUBSYSTEM=usb").is_err());
    assert!(parse_udevadm_monitor_stanza("not a key value line").is_err());
}

#[test]
fn network_manager_parser_and_decoder() {
    let connected = parse_nmcli_monitor_line("wlan0: connected").unwrap();
    assert_eq!(connected.device.as_deref(), Some("wlan0"));
    assert_eq!(connected.event, "state_changed");
    assert_eq!(connected.state, "connected");

    let using_conn = parse_nmcli_monitor_line("wlan0: using connection 'HomeWiFi'").unwrap();
    assert_eq!(using_conn.event, "connection_changed");
    assert_eq!(using_conn.state, "HomeWiFi");

    let global =
        parse_nmcli_monitor_line("Networkmanager is now in the 'connected' state").unwrap();
    assert_eq!(global.device, None);
    assert_eq!(global.event, "global_state");
    assert_eq!(global.state, "connected");

    let mut decoder = NetworkManagerDecoder::new("nmcli");
    let ev = decoder.decode_line("eth0: disconnected", 3000).unwrap();
    assert_eq!(ev.kind, EventSourceKind::NetworkManager);
    assert_eq!(ev.topic, "eth0.state_changed");
    assert_eq!(ev.sequence, 1);

    assert!(parse_nmcli_monitor_line("").is_err());
    assert!(parse_nmcli_monitor_line("no colon here").is_err());
    assert!(parse_nmcli_monitor_line(": connected").is_err());
    assert!(parse_nmcli_monitor_line("eth0:   ").is_err());
}

#[test]
fn pipewire_parser_and_decoder() {
    let sample = r#"{
        "id": 42,
        "type": "PipeWire:Interface:Node",
        "info": {
            "props": {
                "node.name": "alsa_output.pci-0000_00_1f.3.analog-stereo",
                "media.class": "Audio/Sink"
            }
        }
    }"#;
    let parsed = parse_pipewire_event_json(sample).unwrap();
    assert_eq!(parsed.id, 42);
    assert_eq!(parsed.object_type, "PipeWire:Interface:Node");
    assert_eq!(
        parsed.node_name.as_deref(),
        Some("alsa_output.pci-0000_00_1f.3.analog-stereo")
    );
    assert_eq!(parsed.media_class.as_deref(), Some("Audio/Sink"));

    let mut decoder = PipeWireDecoder::new("pw-dump");
    let ev = decoder.decode_line(sample, 4000).unwrap();
    assert_eq!(ev.kind, EventSourceKind::PipeWire);
    assert_eq!(ev.topic, "PipeWire:Interface:Node:Audio/Sink");
    assert_eq!(ev.payload["id"], json!(42));

    assert!(parse_pipewire_event_json("not json").is_err());
    assert!(parse_pipewire_event_json(r#"{"id": 1}"#).is_err());
    assert!(parse_pipewire_event_json(r#"{"id": 1, "type": "Node", "props": []}"#).is_err());
}

#[test]
fn systemd_parser_and_decoder() {
    let sample = r#"{
        "_SYSTEMD_UNIT": "hyprland-monitor-watch.service",
        "ACTIVE_STATE": "active",
        "SUB_STATE": "running",
        "MESSAGE": "Started Hyprland monitor watcher."
    }"#;
    let parsed = parse_systemd_journal_json(sample).unwrap();
    assert_eq!(parsed.unit, "hyprland-monitor-watch.service");
    assert_eq!(parsed.active_state.as_deref(), Some("active"));
    assert_eq!(parsed.sub_state.as_deref(), Some("running"));
    assert_eq!(parsed.message, "Started Hyprland monitor watcher.");

    let mut decoder = SystemdDecoder::new("journald");
    let ev = decoder.decode_line(sample, 5000).unwrap();
    assert_eq!(ev.kind, EventSourceKind::Systemd);
    assert_eq!(ev.topic, "hyprland-monitor-watch.service.active");

    assert!(parse_systemd_journal_json("[]").is_err());
    assert!(parse_systemd_journal_json(r#"{"MESSAGE": "no unit"}"#).is_err());
    assert!(parse_systemd_journal_json(r#"{"UNIT": "a.service"}"#).is_err());
}

#[test]
fn fs_watch_parser_and_decoder() {
    let created = parse_fs_watch_event("CREATE /tmp/example.txt").unwrap();
    assert_eq!(created.kind, FsWatchKind::Create);
    assert_eq!(created.path, "/tmp/example.txt");

    let modified = parse_fs_watch_event("CLOSE_WRITE /tmp/example.txt").unwrap();
    assert_eq!(modified.kind, FsWatchKind::Modify);

    let removed = parse_fs_watch_event("DELETE,ISDIR /tmp/old").unwrap();
    assert_eq!(removed.kind, FsWatchKind::Remove);
    assert_eq!(removed.path, "/tmp/old");

    let renamed = parse_fs_watch_event(r#"{"path":"/tmp/new","kind":"rename"}"#).unwrap();
    assert_eq!(renamed.kind, FsWatchKind::Rename);
    assert_eq!(renamed.path, "/tmp/new");

    let mut decoder = FsWatchDecoder::new("inotify");
    let ev = decoder
        .decode_line("MODIFY /tmp/example.txt", 6000)
        .unwrap();
    assert_eq!(ev.kind, EventSourceKind::FsWatch);
    assert_eq!(ev.topic, "fs.modify");

    assert!(parse_fs_watch_event("").is_err());
    assert!(parse_fs_watch_event("UNKNOWN /tmp/x").is_err());
    assert!(parse_fs_watch_event("CREATE").is_err());
}

// --- Supervision ------------------------------------------------------------

fn make_test_event(seq: u64) -> TypedEvent {
    TypedEvent::new(
        "test-bus",
        EventSourceKind::FsWatch,
        "fs.modify",
        seq,
        seq * 10,
        json!({"path": format!("/tmp/file-{seq}"), "kind": "modify"}),
    )
}

#[test]
fn supervised_producer_reconnects_with_exponential_backoff_and_coalesces_burst() {
    let policy = SupervisionPolicy {
        backoff: BackoffPolicy {
            initial_ms: 1,
            max_ms: 4,
            multiplier: 2,
        },
        max_restarts: Some(5),
        reset_after: Duration::from_secs(60),
        coalesce: CoalescePolicy::LatestOnly,
    };

    let mut supervisor = SupervisedProducer::new(policy, |ctx| match ctx.attempt() {
        1 => {
            ctx.emit_burst((1..=50).map(make_test_event));
            SessionOutcome::Disconnected("bus restarted".to_string())
        }
        2 => SessionOutcome::Disconnected("still restarting".to_string()),
        3 => SessionOutcome::Disconnected("almost ready".to_string()),
        _ => {
            ctx.emit(make_test_event(99));
            SessionOutcome::CleanStop
        }
    });

    let report = supervisor.run();
    assert_eq!(report.final_state, ProducerState::Stopped);
    assert_eq!(report.attempts, 4);
    assert_eq!(report.restarts, 3);
    assert_eq!(report.total_dropped, 49);
    assert_eq!(report.events.len(), 2);
    assert_eq!(report.events[0].sequence, 50);
    assert_eq!(report.events[0].coalesced_count, 49);
    assert_eq!(report.events[1].sequence, 99);

    let delays: Vec<u64> = report
        .lifecycle
        .iter()
        .filter_map(|event| match event {
            LifecycleEvent::Reconnecting { delay_ms, .. } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    assert_eq!(delays, vec![1, 2, 4]);
}

#[test]
fn supervised_producer_resets_backoff_after_healthy_window() {
    let policy = SupervisionPolicy {
        backoff: BackoffPolicy {
            initial_ms: 1,
            max_ms: 8,
            multiplier: 2,
        },
        max_restarts: Some(2),
        reset_after: Duration::from_millis(15),
        coalesce: CoalescePolicy::DropOldest { capacity: 2 },
    };

    let mut supervisor = SupervisedProducer::new(policy, |ctx| match ctx.attempt() {
        1 => SessionOutcome::Disconnected("blip 1".to_string()),
        2 => {
            thread::sleep(Duration::from_millis(25));
            SessionOutcome::Disconnected("blip after healthy window".to_string())
        }
        _ => SessionOutcome::CleanStop,
    });

    let report = supervisor.run();
    assert_eq!(report.final_state, ProducerState::Stopped);
    assert!(
        report
            .lifecycle
            .iter()
            .any(|event| matches!(event, LifecycleEvent::BackoffReset { .. })),
        "expected BackoffReset in lifecycle: {:?}",
        report.lifecycle
    );
    let delays: Vec<u64> = report
        .lifecycle
        .iter()
        .filter_map(|event| match event {
            LifecycleEvent::Reconnecting { delay_ms, .. } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    assert_eq!(delays, vec![1, 1]);
}

#[test]
fn supervised_producer_escalates_failure_when_max_restarts_exhausted() {
    let policy = SupervisionPolicy {
        backoff: BackoffPolicy {
            initial_ms: 1,
            max_ms: 2,
            multiplier: 2,
        },
        max_restarts: Some(2),
        reset_after: Duration::from_secs(60),
        coalesce: CoalescePolicy::LatestOnly,
    };

    let mut supervisor = SupervisedProducer::new(policy, |_ctx| {
        SessionOutcome::Disconnected("bus unavailable".to_string())
    });

    let report = supervisor.run();
    assert_eq!(report.attempts, 3);
    assert_eq!(report.restarts, 2);
    assert!(matches!(
        report.final_state,
        ProducerState::Failed { restarts: 2, .. }
    ));
    assert!(matches!(
        report.lifecycle.last(),
        Some(LifecycleEvent::Failed { restarts: 2, .. })
    ));
}

#[test]
fn supervised_producer_honors_cooperative_stop_during_long_backoff() {
    let policy = SupervisionPolicy {
        backoff: BackoffPolicy {
            initial_ms: 30_000,
            max_ms: 60_000,
            multiplier: 2,
        },
        max_restarts: Some(10),
        reset_after: Duration::from_secs(60),
        coalesce: CoalescePolicy::LatestOnly,
    };

    let mut supervisor = SupervisedProducer::new(policy, |_ctx| {
        SessionOutcome::Disconnected("temporary loss".to_string())
    });
    let stop = supervisor.stop_signal();
    let stopper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        stop.stop();
    });

    let start = Instant::now();
    let report = supervisor.run();
    let elapsed = start.elapsed();
    stopper.join().unwrap();

    assert_eq!(report.final_state, ProducerState::Stopped);
    assert!(
        elapsed < Duration::from_secs(2),
        "cooperative stop took too long: {elapsed:?}"
    );
}

// --- JSON Schema conformance ------------------------------------------------

#[test]
fn contract_and_typed_events_conform_to_published_schema() {
    let schema = load_schema("docs/schemas/event-source.v1.schema.json");

    for kind in [
        EventSourceKind::Dbus,
        EventSourceKind::Udev,
        EventSourceKind::NetworkManager,
        EventSourceKind::PipeWire,
        EventSourceKind::Systemd,
        EventSourceKind::FsWatch,
    ] {
        let contract = EventSourceContract::default_for(kind);
        let serialized = contract.to_json().unwrap();
        let value: Value = serde_json::from_str(&serialized).unwrap();
        assert_conforms(&schema, &value);
        let roundtrip = EventSourceContract::from_json(&serialized).unwrap();
        assert_eq!(roundtrip, contract);
    }

    let drop_oldest_contract = EventSourceContract {
        version: 1,
        kind: EventSourceKind::Udev,
        schema: "execute.event-source.udev/1".to_string(),
        coalesce_policy: CoalescePolicy::DropOldest { capacity: 16 },
        backoff: BackoffPolicy {
            initial_ms: 50,
            max_ms: 5_000,
            multiplier: 2,
        },
        max_restarts: None,
        health_timeout_ms: 10_000,
    };
    let drop_value: Value = serde_json::from_str(&drop_oldest_contract.to_json().unwrap()).unwrap();
    assert_conforms(&schema, &drop_value);

    // Every decoder produces schema-valid TypedEvent envelopes.
    let mut dbus = DbusDecoder::new("session-bus");
    let dbus_ev = dbus
        .decode_line(
            "signal sender=:1.42 path=/org/bluez/hci0; interface=org.freedesktop.DBus.Properties; member=PropertiesChanged string \"org.bluez.Device1\"",
            1,
        )
        .unwrap();
    assert!(dbus_ev.is_none());
    let dbus_ev = dbus.flush(1).unwrap().unwrap();
    assert_conforms(&schema, &serde_json::to_value(&dbus_ev).unwrap());

    let mut udev = UdevDecoder::new("udev");
    let udev_ev = udev
        .decode_stanza("ACTION=add\nDEVPATH=/devices/usb1\nSUBSYSTEM=usb\n", 2)
        .unwrap();
    assert_conforms(&schema, &serde_json::to_value(&udev_ev).unwrap());

    let mut nm = NetworkManagerDecoder::new("nmcli");
    let nm_ev = nm.decode_line("wlan0: connected", 3).unwrap();
    assert_conforms(&schema, &serde_json::to_value(&nm_ev).unwrap());

    let mut pw = PipeWireDecoder::new("pw-dump");
    let pw_ev = pw
        .decode_line(
            r#"{"id":7,"type":"PipeWire:Interface:Node","props":{"node.name":"sink0","media.class":"Audio/Sink"}}"#,
            4,
        )
        .unwrap();
    assert_conforms(&schema, &serde_json::to_value(&pw_ev).unwrap());

    let mut sd = SystemdDecoder::new("journald");
    let sd_ev = sd
        .decode_line(
            r#"{"UNIT":"pipewire.service","ACTIVE_STATE":"active","SUB_STATE":"running","MESSAGE":"ok"}"#,
            5,
        )
        .unwrap();
    assert_conforms(&schema, &serde_json::to_value(&sd_ev).unwrap());

    let mut fw = FsWatchDecoder::new("inotify");
    let fw_ev = fw.decode_line("CREATE /tmp/new-file", 6).unwrap();
    assert_conforms(&schema, &serde_json::to_value(&fw_ev).unwrap());

    // Damaged documents must be rejected.
    let mut bad_contract = drop_value.clone();
    bad_contract["version"] = json!(2);
    assert_rejects(&schema, &bad_contract);

    let mut unknown_kind = drop_value.clone();
    unknown_kind["kind"] = json!("bluetooth_magic");
    assert_rejects(&schema, &unknown_kind);

    let mut extra_field = drop_value;
    extra_field["unexpected"] = json!(true);
    assert_rejects(&schema, &extra_field);

    let mut bad_event = serde_json::to_value(&fw_ev).unwrap();
    bad_event["payload"]["kind"] = json!("exploded");
    assert_rejects(&schema, &bad_event);

    let mut bad_protocol = serde_json::to_value(&nm_ev).unwrap();
    bad_protocol["protocol"] = json!("execute.event-source/99");
    assert_rejects(&schema, &bad_protocol);
}
