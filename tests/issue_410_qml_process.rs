//! Issue #410: Reusable Quickshell `ExecuteProcess` QML component and Omarchy
//! bar-widget example replacing raw shell-wrapper `Process` call sites.

use std::path::Path;

fn project() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn quickshell_dir() -> std::path::PathBuf {
    project().join("desktop/quickshell")
}

fn read_qml(name: &str) -> String {
    let path = quickshell_dir().join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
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
fn execute_process_qml_uses_argv_invocation_without_shell_or_eval() {
    let qml = read_qml("ExecuteProcess.qml");

    assert!(qml.contains("import QtQuick"));
    assert!(qml.contains("import Quickshell.Io"));
    assert!(qml.contains("Process {"));
    assert!(qml.contains("SplitParser {"));
    assert!(qml.contains("const argv = [executable, \"run\"];"));
    assert!(qml.contains("argv.push(\"--daemon\")"));
    assert!(qml.contains("argv.push(\"--json-errors\")"));
    assert!(qml.contains("argv.push(\"--manifest-dir\")"));
    assert!(qml.contains("argv.push(\"--total-timeout-ms\")"));
    assert!(qml.contains("argv.push(\"--input\")"));
    assert!(qml.contains("argv.push(\"--\")"));
    assert!(qml.contains("proc.command = argv;"));

    for forbidden in [
        "bash -c",
        "sh -c",
        "\"bash\"",
        "\"sh\"",
        "/bin/bash",
        "/bin/sh",
        "cmd.exe",
        "eval(",
        "Qt.createQmlObject",
        "Quickshell.execDetached",
        "ShellRoot",
    ] {
        assert!(
            !qml.contains(forbidden),
            "ExecuteProcess.qml must not contain {forbidden:?}"
        );
    }

    assert!(
        check_balanced_delimiters(&qml).is_ok(),
        "ExecuteProcess.qml delimiters must balance: {:?}",
        check_balanced_delimiters(&qml)
    );
}

#[test]
fn execute_process_qml_exposes_typed_properties_and_signals() {
    let qml = read_qml("ExecuteProcess.qml");

    for prop in [
        "property string program:",
        "property string executable:",
        "property string manifestDir:",
        "property var inputs:",
        "property var args:",
        "property int timeoutMs:",
        "property bool jsonOutput:",
        "property bool jsonErrors:",
        "property bool useDaemon:",
        "property int maxOutputBytes:",
        "property bool running:",
        "property int exitCode:",
        "property string stdout:",
        "property string stderr:",
        "property var result:",
        "property var error:",
        "property bool outputTruncated:",
    ] {
        assert!(
            qml.contains(prop),
            "ExecuteProcess.qml must declare typed property {prop:?}"
        );
    }

    for sig in [
        "signal finished(int exitCode, var result, string stderr)",
        "signal failed(string code, string message)",
        "signal lineReceived(string line)",
    ] {
        assert!(
            qml.contains(sig),
            "ExecuteProcess.qml must declare typed signal {sig:?}"
        );
    }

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
            "ExecuteProcess.qml must not shadow Item property with {shadowed:?}"
        );
    }
}

#[test]
fn execute_process_qml_validates_inputs_bounds_output_and_cleans_up() {
    let qml = read_qml("ExecuteProcess.qml");

    assert!(qml.contains("function isValidInputKey(key): bool"));
    assert!(qml.contains("/^[A-Za-z_][A-Za-z0-9_.-]*$/.test(key)"));
    assert!(qml.contains("function containsForbiddenControlChars(value): bool"));
    assert!(qml.contains("/[\\x00\\r\\n]/.test(value)"));
    assert!(qml.contains("function isSafeCliToken(value): bool"));
    assert!(qml.contains("!value.startsWith(\"-\")"));
    assert!(qml.contains("Object.keys(inputMap).sort()"));
    assert!(qml.contains("invalid_input_key"));
    assert!(qml.contains("invalid_input_value"));
    assert!(qml.contains("invalid_inputs"));
    assert!(qml.contains("invalid_args"));

    assert!(qml.contains("function utf8ByteLength(text): int"));
    assert!(qml.contains("function appendBounded(current, currentBytes, line, limitBytes)"));
    assert!(qml.contains("output_truncated"));
    assert!(qml.contains("invalid_json"));
    assert!(qml.contains("JSON.parse(stdout)"));
    assert!(qml.contains("execute.error/1"));
    assert!(qml.contains("function parseStructuredError(candidateLine)"));

    assert!(qml.contains("function start(): bool"));
    assert!(qml.contains("function cancel()"));
    assert!(qml.contains("function stop()"));
    assert!(qml.contains("function reset()"));
    assert!(qml.contains("function teardown()"));
    assert!(qml.contains("Component.onDestruction: root.teardown()"));
    assert!(qml.contains("watchdogTimer"));
    assert!(qml.contains("handleTimeout()"));
    assert!(qml.contains("activeRunId"));
    assert!(qml.contains("lineReceived(String(line))"));
}

#[test]
fn execute_process_example_uses_component_and_omarchy_safety_conventions() {
    let qml = read_qml("ExecuteProcessExample.qml");

    assert!(qml.contains("import QtQuick"));
    assert!(qml.contains("import Quickshell"));
    assert!(qml.contains("import qs.Commons as Commons"));
    assert!(qml.contains("ExecuteProcess {"));
    assert!(qml.contains("onFinished:"));
    assert!(qml.contains("onFailed:"));
    assert!(qml.contains("onLineReceived:"));
    assert!(qml.contains("jsonOutput: true"));
    assert!(qml.contains("useDaemon: true"));
    assert!(qml.contains("Component.onDestruction: root.teardown()"));
    assert!(qml.contains("statusProcess.cancel()"));
    assert!(qml.contains("pollTimer.stop()"));

    for token in [
        "Commons.Color.bar.text",
        "Commons.Color.accent",
        "Commons.Color.urgent",
        "Commons.Style.cornerRadius",
        "Commons.Style.font.family",
        "Commons.Style.font.body",
    ] {
        assert!(
            qml.contains(token),
            "ExecuteProcessExample.qml must bind Omarchy theme token {token:?}"
        );
    }

    let text_elements = qml.matches("Text {").count();
    let plain_text_flags = qml.matches("textFormat: Text.PlainText").count();
    assert!(
        text_elements > 0,
        "expected Text elements in ExecuteProcessExample.qml"
    );
    assert_eq!(
        text_elements, plain_text_flags,
        "every Text element in ExecuteProcessExample.qml must set textFormat: Text.PlainText"
    );

    assert!(
        !qml.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed == "Process {" || trimmed.starts_with("Process {")
        }),
        "ExecuteProcessExample.qml must not instantiate a raw Process"
    );

    for forbidden in [
        "bash -c",
        "sh -c",
        "\"bash\"",
        "\"sh\"",
        "eval(",
        "Qt.createQmlObject",
        "Quickshell.execDetached",
        "ShellRoot",
    ] {
        assert!(
            !qml.contains(forbidden),
            "ExecuteProcessExample.qml must not contain {forbidden:?}"
        );
    }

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
            "ExecuteProcessExample.qml must not shadow Item property with {shadowed:?}"
        );
    }

    assert!(
        check_balanced_delimiters(&qml).is_ok(),
        "ExecuteProcessExample.qml delimiters must balance: {:?}",
        check_balanced_delimiters(&qml)
    );
}
