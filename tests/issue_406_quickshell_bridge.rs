//! Issue #406: Omarchy Quickshell bridge plugin manifest, protocol v1/v2
//! parity, NDJSON framing, theme token bindings, and standalone `shell.qml`
//! contract preservation.

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

fn project() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn quickshell_dir() -> std::path::PathBuf {
    project().join("desktop/quickshell")
}

fn read_plugin_json() -> Value {
    let path = quickshell_dir().join("plugin.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|error| panic!("parsing {}: {error}", path.display()))
}

fn read_bridge_qml() -> String {
    let path = quickshell_dir().join("ExecuteBridge.qml");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
}

fn read_shell_qml() -> String {
    let path = quickshell_dir().join("shell.qml");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
}

fn is_safe_relative_entry_point(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('/')
        && !value.contains("..")
        && !value.contains('\\')
        && !value.chars().any(|ch| ch.is_control())
}

fn extract_str_set(value: Option<&Value>) -> BTreeSet<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn check_balanced_delimiters(source: &str) -> Result<(), String> {
    let mut stack: Vec<char> = Vec::new();
    let chars: Vec<char> = source.chars().collect();
    let mut i = 0;
    let mut in_string: Option<char> = None;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();

        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if ch == '*' && next == Some('/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(quote) = in_string {
            if ch == '\\' {
                i += 2;
                continue;
            }
            if ch == quote {
                in_string = None;
            }
            i += 1;
            continue;
        }

        if ch == '/' && next == Some('/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if ch == '/' && next == Some('*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_string = Some(ch);
            i += 1;
            continue;
        }

        if matches!(ch, '{' | '(' | '[') {
            stack.push(ch);
        } else if matches!(ch, '}' | ')' | ']') {
            let expected = match ch {
                '}' => '{',
                ')' => '(',
                ']' => '[',
                _ => unreachable!(),
            };
            match stack.pop() {
                Some(open) if open == expected => {}
                other => {
                    return Err(format!(
                        "mismatched delimiter {ch:?} at char index {i}, stack top {other:?}"
                    ));
                }
            }
        }
        i += 1;
    }

    if !stack.is_empty() {
        return Err(format!("unclosed delimiters: {stack:?}"));
    }
    Ok(())
}

#[test]
fn plugin_json_matches_omarchy_manifest_schema() {
    let manifest = read_plugin_json();

    assert_eq!(manifest["schemaVersion"].as_u64(), Some(1));
    assert_eq!(manifest["id"].as_str(), Some("execute.bridge"));
    assert_eq!(manifest["keepLoaded"].as_bool(), Some(true));

    for field in ["name", "version", "author", "description"] {
        let value = manifest[field].as_str().unwrap_or("");
        assert!(
            !value.is_empty(),
            "plugin.json field {field:?} must be non-empty"
        );
    }

    let id = manifest["id"].as_str().unwrap();
    assert!(
        !id.contains('/') && !id.contains("..") && !id.chars().any(char::is_control),
        "plugin id must be a safe directory name"
    );

    let kinds = extract_str_set(manifest.get("kinds"));
    for required_kind in ["service", "bar-widget", "panel", "overlay"] {
        assert!(
            kinds.contains(required_kind),
            "plugin.json must declare kind {required_kind:?}"
        );
    }

    let entry_points = manifest["entryPoints"]
        .as_object()
        .expect("entryPoints must be an object");
    for key in ["service", "barWidget", "panel", "overlay"] {
        let rel = entry_points
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("missing entryPoints.{key}"));
        assert!(
            is_safe_relative_entry_point(rel),
            "entryPoints.{key} ({rel:?}) must be a safe relative path"
        );
        assert!(
            quickshell_dir().join(rel).is_file(),
            "entryPoints.{key} target {rel:?} must exist under desktop/quickshell/"
        );
    }

    let default_section = manifest["barWidget"]["defaultSection"]
        .as_str()
        .unwrap_or("");
    assert!(
        matches!(default_section, "left" | "center" | "right"),
        "barWidget.defaultSection must be a valid Omarchy bar section, got {default_section:?}"
    );
}

#[test]
fn plugin_json_declares_execute_protocol_and_capabilities() {
    let manifest = read_plugin_json();
    let exec = manifest["execute"]
        .as_object()
        .expect("plugin.json must include execute metadata object");

    assert_eq!(
        exec.get("protocol").and_then(Value::as_str),
        Some("execute.renderer")
    );
    assert_eq!(exec.get("protocolMinimum").and_then(Value::as_u64), Some(1));
    assert_eq!(exec.get("protocolMaximum").and_then(Value::as_u64), Some(2));
    assert_eq!(
        exec.get("renderer").and_then(Value::as_str),
        Some("quickshell-qml")
    );
    assert_eq!(
        exec.get("transport").and_then(Value::as_str),
        Some("ndjson-ipc")
    );
    assert_eq!(
        exec.get("maxFrameBytes").and_then(Value::as_u64),
        Some(1_048_576)
    );
    assert_eq!(exec.get("maxWidgets").and_then(Value::as_u64), Some(256));
    assert_eq!(
        exec.get("maxQueuedEvents").and_then(Value::as_u64),
        Some(256)
    );

    let backends = extract_str_set(exec.get("backends"));
    for backend in [
        "omarchy:bar-widget",
        "omarchy:panel",
        "omarchy:overlay",
        "omarchy:service",
    ] {
        assert!(
            backends.contains(backend),
            "plugin.json execute.backends must include {backend:?}"
        );
    }

    let components = extract_str_set(exec.get("components"));
    for component in [
        "text", "button", "surface", "row", "column", "label", "icon", "image", "progress",
        "slider", "list", "toggle",
    ] {
        assert!(
            components.contains(component),
            "plugin.json execute.components must include {component:?}"
        );
    }

    let signals = extract_str_set(exec.get("signals"));
    for signal in [
        "clicked",
        "changed",
        "activated",
        "selection_changed",
        "toggled",
    ] {
        assert!(
            signals.contains(signal),
            "plugin.json execute.signals must include {signal:?}"
        );
    }

    let capabilities = extract_str_set(exec.get("capabilities"));
    assert!(capabilities.contains("desktop.render"));
    assert!(capabilities.contains("ipc.request"));
}

#[test]
fn execute_bridge_qml_implements_protocol_v1_v2_and_ndjson_framing() {
    let qml = read_bridge_qml();

    assert!(qml.contains("property int protocolMinimum: 1"));
    assert!(qml.contains("property int protocolMaximum: 2"));
    assert!(qml.contains("protocol: \"execute.renderer\""));
    assert!(qml.contains("renderer: \"quickshell-qml\""));
    assert!(qml.contains("IpcHandler"));
    assert!(qml.contains("function request(frame: string): string"));
    assert!(qml.contains("function requestStream(ndjson: string): string"));
    assert!(qml.contains("function reset(): string"));
    assert!(qml.contains("function status(): string"));
    assert!(qml.contains("function handleLine(rawLine: string): string"));
    assert!(qml.contains("function handleNdjson(chunk: string): string"));
    assert!(qml.contains("function utf8ByteLength(text): int"));

    for cmd in [
        "negotiate",
        "instantiate",
        "patch",
        "destroy",
        "poll_events",
        "ack_events",
    ] {
        let token = format!("\"{cmd}\"");
        assert!(
            qml.contains(&token),
            "ExecuteBridge.qml must handle protocol command {cmd:?}"
        );
    }

    for component in [
        "text", "button", "surface", "row", "column", "label", "icon", "image", "progress",
        "slider", "list", "toggle",
    ] {
        let arm = format!("case \"{component}\":");
        assert!(
            qml.contains(&arm),
            "ExecuteBridge.qml must dispatch component {component:?}"
        );
    }

    for signal in [
        "clicked",
        "changed",
        "activated",
        "selection_changed",
        "toggled",
    ] {
        let token = format!("\"{signal}\"");
        assert!(
            qml.contains(&token),
            "ExecuteBridge.qml must forward signal {signal:?}"
        );
    }

    assert!(qml.contains("import Quickshell.Wayland"));
    assert!(qml.contains("PanelWindow"));
    assert!(qml.contains("WlrLayershell.layer"));
    assert!(qml.contains("WlrLayershell.keyboardFocus"));
}

#[test]
fn execute_bridge_qml_enforces_lifecycle_revision_and_safety_invariants() {
    let qml = read_bridge_qml();

    for guard in [
        "frame_too_large",
        "batch_too_large",
        "stale_session",
        "stale_generation",
        "stale_revision",
        "widget_limit",
        "duplicate_widget",
        "unknown_widget",
        "eventOverflow",
        "bridge_torn_down",
    ] {
        assert!(
            qml.contains(guard),
            "ExecuteBridge.qml must enforce guard {guard:?}"
        );
    }

    assert!(qml.contains("function resetSessionState("));
    assert!(qml.contains("function teardown()"));
    assert!(qml.contains("Component.onDestruction: root.teardown()"));
    assert!(qml.contains("widget.revision !== sourceRevision"));
    assert!(qml.contains("nextGeneration < generation"));
    assert!(qml.contains("widgetModel.clear()"));
    assert!(qml.contains("surfaceModel.clear()"));
    assert!(qml.contains("barModel.clear()"));
    assert!(qml.contains("ndjsonBuffer = \"\""));
    assert!(qml.contains("function isSafeImagePath(path): bool"));

    for forbidden in ["Qt.createQmlObject", "Quickshell.execDetached", "eval("] {
        assert!(
            !qml.contains(forbidden),
            "ExecuteBridge.qml must not call {forbidden:?}"
        );
    }

    assert!(
        !qml.contains("ShellRoot"),
        "Omarchy plugin ExecuteBridge.qml must not declare a standalone ShellRoot"
    );
}

#[test]
fn execute_bridge_qml_binds_omarchy_theme_and_plain_text_safety() {
    let qml = read_bridge_qml();

    assert!(qml.contains("import qs.Commons as Commons"));
    for token in [
        "Commons.Color.bar.background",
        "Commons.Color.bar.text",
        "Commons.Color.bar.active",
        "Commons.Color.popups.background",
        "Commons.Color.popups.text",
        "Commons.Color.popups.border",
        "Commons.Color.foreground",
        "Commons.Color.background",
        "Commons.Color.accent",
        "Commons.Color.urgent",
        "Commons.Color.muted",
        "Commons.Style.cornerRadius",
        "Commons.Style.font.family",
        "Commons.Style.font.body",
        "Commons.Style.font.caption",
        "Commons.Style.duration(",
    ] {
        assert!(
            qml.contains(token),
            "ExecuteBridge.qml must bind Omarchy theme token {token:?}"
        );
    }

    let text_elements = qml.matches("Text {").count();
    let plain_text_flags = qml.matches("textFormat: Text.PlainText").count();
    assert!(
        text_elements > 0,
        "expected Text elements in ExecuteBridge.qml"
    );
    assert_eq!(
        text_elements, plain_text_flags,
        "every Text element in ExecuteBridge.qml must explicitly set textFormat: Text.PlainText"
    );

    for shadowed in [
        "property var state:",
        "property int state:",
        "property string state:",
        "property bool visible:",
        "property bool enabled:",
        "property int width:",
        "property int height:",
        "property real opacity:",
    ] {
        assert!(
            !qml.contains(shadowed),
            "ExecuteBridge.qml must not shadow Item property with {shadowed:?}"
        );
    }

    assert!(
        check_balanced_delimiters(&qml).is_ok(),
        "ExecuteBridge.qml delimiters must balance: {:?}",
        check_balanced_delimiters(&qml)
    );
}

#[test]
fn standalone_shell_qml_and_readme_contracts_remain_intact() {
    let shell = read_shell_qml();
    assert!(shell.contains("ShellRoot"));
    assert!(shell.contains("property string ipcTarget: \"__EXECUTE_RENDERER_IPC_TARGET__\""));
    assert!(shell.contains("property int protocolMinimum: 1"));
    assert!(shell.contains("property int protocolMaximum: 2"));
    assert!(shell.contains("renderer: \"quickshell-qml\""));
    for component in [
        "text", "button", "surface", "row", "column", "label", "icon", "image", "progress",
        "slider", "list", "toggle",
    ] {
        assert!(
            shell.contains(&format!("case \"{component}\":")),
            "standalone shell.qml must keep component {component:?}"
        );
    }

    let readme = std::fs::read_to_string(quickshell_dir().join("README.md"))
        .expect("reading desktop/quickshell/README.md");
    for required in [
        "execute.bridge",
        "ExecuteBridge.qml",
        "plugin.json",
        "manifest.json",
        "~/.config/omarchy/plugins/execute.bridge",
        "shell.qml",
        "rm -rf ~/.config/omarchy/plugins/execute.bridge",
    ] {
        assert!(
            readme.contains(required),
            "desktop/quickshell/README.md must document {required:?}"
        );
    }
}
