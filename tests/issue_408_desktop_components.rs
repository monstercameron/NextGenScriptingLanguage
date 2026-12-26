//! Issue #408: Desktop renderer protocol v2 component schemas, Quickshell QML
//! dispatcher coverage, and v2 OSD/menu example programs.

use serde_json::{json, Value};
use std::path::Path;

fn project() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn load_schema() -> Value {
    let path = project().join("docs/schemas/desktop-v2.schema.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|error| panic!("parsing {}: {error}", path.display()))
}

fn validate(root: &Value, schema: &Value, value: &Value) -> Result<(), String> {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let pointer = reference
            .strip_prefix('#')
            .ok_or_else(|| format!("unsupported $ref {reference}"))?;
        let target = root
            .pointer(pointer)
            .ok_or_else(|| format!("dangling $ref {reference}"))?;
        return validate(root, target, value);
    }

    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let matches = branches
            .iter()
            .filter(|branch| validate(root, branch, value).is_ok())
            .count();
        if matches != 1 {
            return Err(format!(
                "expected exactly 1 oneOf branch match, got {matches} for {value}"
            ));
        }
    }

    if let Some(expected) = schema.get("const") {
        if value != expected {
            return Err(format!("expected const {expected}, got {value}"));
        }
    }

    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.iter().any(|candidate| candidate == value) {
            return Err(format!("value {value} not in enum {allowed:?}"));
        }
    }

    if let Some(expected_type) = schema.get("type") {
        let types: Vec<&str> = match expected_type {
            Value::String(single) => vec![single.as_str()],
            Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !types.is_empty() && !types.iter().any(|ty| matches_type(ty, value)) {
            return Err(format!("expected type {types:?}, got {value}"));
        }
    }

    match value {
        Value::String(text) => {
            if let Some(min_len) = schema.get("minLength").and_then(Value::as_u64) {
                if (text.chars().count() as u64) < min_len {
                    return Err(format!("string {text:?} shorter than minLength {min_len}"));
                }
            }
        }
        Value::Number(number) => {
            let num = number.as_f64().unwrap_or(f64::NAN);
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
                if num < min {
                    return Err(format!("number {num} < minimum {min}"));
                }
            }
            if let Some(ex_min) = schema.get("exclusiveMinimum").and_then(Value::as_f64) {
                if num <= ex_min {
                    return Err(format!("number {num} <= exclusiveMinimum {ex_min}"));
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for item in items {
                    validate(root, item_schema, item)?;
                }
            }
        }
        Value::Object(map) => {
            if let Some(max_props) = schema.get("maxProperties").and_then(Value::as_u64) {
                if (map.len() as u64) > max_props {
                    return Err(format!("object has {} properties > {max_props}", map.len()));
                }
            }
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(key) {
                        return Err(format!("missing required field {key:?}"));
                    }
                }
            }
            let props = schema.get("properties").and_then(Value::as_object);
            let additional = schema.get("additionalProperties");
            for (key, field_value) in map {
                if let Some(field_schema) = props.and_then(|p| p.get(key)) {
                    validate(root, field_schema, field_value)?;
                } else if let Some(Value::Bool(false)) = additional {
                    return Err(format!("unexpected additional property {key:?}"));
                } else if let Some(add_schema) = additional.filter(|v| v.is_object()) {
                    validate(root, add_schema, field_value)?;
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn matches_type(expected: &str, value: &Value) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn assert_valid(root: &Value, def: &str, value: &Value) {
    let schema = json!({ "$ref": format!("#/$defs/{def}") });
    if let Err(error) = validate(root, &schema, value) {
        panic!("expected {def} to accept {value}, got error: {error}");
    }
}

fn assert_invalid(root: &Value, def: &str, value: &Value) {
    let schema = json!({ "$ref": format!("#/$defs/{def}") });
    if validate(root, &schema, value).is_ok() {
        panic!("expected {def} to reject {value}");
    }
}

#[test]
fn schema_metadata_targets_draft_2020_12() {
    let schema = load_schema();
    assert_eq!(
        schema.get("$schema").and_then(Value::as_str),
        Some("https://json-schema.org/draft/2020-12/schema")
    );
    assert_eq!(
        schema.get("$id").and_then(Value::as_str),
        Some("https://execute.invalid/schemas/desktop-v2.schema.json")
    );
}

#[test]
fn v1_components_remain_valid_and_strict() {
    let schema = load_schema();
    assert_valid(
        &schema,
        "component_v1",
        &json!({ "component": "text", "text": "hello" }),
    );
    assert_valid(
        &schema,
        "component_v1",
        &json!({ "component": "button", "text": "OK", "enabled": true }),
    );
    assert_invalid(
        &schema,
        "component_v1",
        &json!({ "component": "text", "text": "hello", "extra": 1 }),
    );
    assert_invalid(
        &schema,
        "component_v1",
        &json!({ "component": "button", "text": "OK" }),
    );
    assert_invalid(
        &schema,
        "component_v1",
        &json!({ "component": "slider", "value": 50 }),
    );
}

#[test]
fn v2_components_accept_valid_payloads() {
    let schema = load_schema();
    let samples = [
        json!({
            "component": "surface",
            "layer": "overlay",
            "anchors": { "bottom": true, "left": false, "right": false, "top": false },
            "margins": { "top": 0, "bottom": 48, "left": 0, "right": 0 },
            "exclusive_zone": 0,
            "monitor": "focused",
            "keyboard_interactivity": "on_demand",
            "namespace": "execute-osd",
            "width": 320,
            "height": 88,
            "visible": true,
            "auto_hide_ms": 1500,
            "child": {
                "component": "column",
                "spacing": 6,
                "padding": 8,
                "alignment": "stretch",
                "children": [
                    {
                        "component": "row",
                        "spacing": 8,
                        "children": [
                            { "component": "icon", "name": "audio-volume-high", "size": 18 },
                            { "component": "label", "text": "Volume", "icon": "audio-volume-high", "bold": true, "elide": "right" }
                        ]
                    },
                    { "component": "image", "path": "/tmp/art.png", "max_width": 64, "max_height": 64, "fill_mode": "preserve_aspect_fit" },
                    { "component": "progress", "value": 65, "minimum": 0, "maximum": 100, "indeterminate": false, "label": "Output" },
                    { "component": "slider", "value": 65, "minimum": 0, "maximum": 100, "step": 5, "enabled": true, "debounce_ms": 50 },
                    { "component": "toggle", "checked": false, "text": "Mute", "enabled": true },
                    {
                        "component": "list",
                        "selected_index": 0,
                        "max_height": 200,
                        "keyboard_navigation": true,
                        "items": [
                            { "id": "item-1", "label": "First", "icon": "emblem-default", "subtitle": "Option one", "enabled": true }
                        ]
                    }
                ]
            }
        }),
        json!({ "component": "row", "children": [] }),
        json!({ "component": "column", "children": [] }),
        json!({ "component": "label", "text": "Status" }),
        json!({ "component": "icon", "name": "dialog-information" }),
        json!({ "component": "image", "path": "/usr/share/icons/app.png" }),
        json!({ "component": "progress", "value": 0.5 }),
        json!({ "component": "slider", "value": 42.5 }),
        json!({ "component": "list", "items": [{ "id": "a", "label": "Alpha" }] }),
        json!({ "component": "toggle", "checked": true }),
    ];

    for sample in &samples {
        assert_valid(&schema, "component_v2", sample);
        assert_valid(&schema, "component_node", sample);
    }

    assert_valid(
        &schema,
        "signal_event",
        &json!({ "signal": "clicked", "payload": {} }),
    );
    assert_valid(
        &schema,
        "signal_event",
        &json!({ "signal": "changed", "payload": { "value": 72.5 } }),
    );
    assert_valid(
        &schema,
        "signal_event",
        &json!({ "signal": "activated", "payload": { "index": 0, "id": "theme", "label": "Switch Theme" } }),
    );
    assert_valid(
        &schema,
        "signal_event",
        &json!({ "signal": "selection_changed", "payload": { "index": -1, "id": null } }),
    );
    assert_valid(
        &schema,
        "signal_event",
        &json!({ "signal": "toggled", "payload": { "checked": true } }),
    );
}

#[test]
fn v2_components_reject_invalid_payloads() {
    let schema = load_schema();
    let invalid = [
        json!({ "component": "surface", "layer": "floating" }),
        json!({ "component": "surface", "layer": "overlay", "exclusive_zone": -2 }),
        json!({ "component": "surface", "layer": "overlay", "keyboard_interactivity": "always" }),
        json!({ "component": "surface", "layer": "overlay", "margins": { "top": -5 } }),
        json!({ "component": "surface", "layer": "overlay", "unknown": true }),
        json!({ "component": "row" }),
        json!({ "component": "column", "children": "not-an-array" }),
        json!({ "component": "label" }),
        json!({ "component": "icon", "name": "" }),
        json!({ "component": "image", "path": "" }),
        json!({ "component": "image", "path": "/a.png", "fill_mode": "tile" }),
        json!({ "component": "progress", "value": "50" }),
        json!({ "component": "slider", "value": 50, "step": 0 }),
        json!({ "component": "slider", "value": 50, "debounce_ms": -1 }),
        json!({ "component": "list", "items": [{ "label": "Missing id" }] }),
        json!({ "component": "list", "items": [], "selected_index": -2 }),
        json!({ "component": "toggle", "checked": "yes" }),
    ];

    for payload in &invalid {
        assert_invalid(&schema, "component_node", payload);
    }

    assert_invalid(
        &schema,
        "signal_event",
        &json!({ "signal": "changed", "payload": { "value": "loud" } }),
    );
    assert_invalid(
        &schema,
        "signal_event",
        &json!({ "signal": "activated", "payload": { "index": -1, "id": "x", "label": "X" } }),
    );
    assert_invalid(
        &schema,
        "signal_event",
        &json!({ "signal": "toggled", "payload": {} }),
    );
}

#[test]
fn quickshell_qml_dispatches_all_v1_and_v2_components() {
    let qml = std::fs::read_to_string(project().join("desktop/quickshell/shell.qml"))
        .expect("reading shell.qml");

    assert!(
        qml.contains("property string ipcTarget: \"__EXECUTE_RENDERER_IPC_TARGET__\""),
        "shell.qml must preserve the Rust IPC target placeholder"
    );
    assert!(qml.contains("property int protocolMinimum: 1"));
    assert!(qml.contains("property int protocolMaximum: 2"));
    assert!(qml.contains("import Quickshell.Wayland"));
    assert!(qml.contains("PanelWindow"));
    assert!(qml.contains("WlrLayershell.layer"));
    assert!(qml.contains("WlrLayershell.keyboardFocus"));

    for component in [
        "text", "button", "surface", "row", "column", "label", "icon", "image", "progress",
        "slider", "list", "toggle",
    ] {
        let arm = format!("case \"{component}\":");
        assert!(
            qml.contains(&arm),
            "shell.qml must dispatch component {component:?}"
        );
    }

    for signal in ["clicked", "changed", "activated", "toggled"] {
        let token = format!("\"{signal}\"");
        assert!(
            qml.contains(&token),
            "shell.qml must emit signal {signal:?}"
        );
    }
}

#[test]
fn desktop_v2_examples_parse_cleanly() {
    for rel in [
        "examples/desktop-osd-v2.program",
        "examples/desktop-menu-v2.program",
    ] {
        let source = std::fs::read_to_string(project().join(rel))
            .unwrap_or_else(|error| panic!("reading {rel}: {error}"));
        flow::parser::parse(&source)
            .unwrap_or_else(|error| panic!("{rel} failed to parse: {error:#}"));
    }
}
