#![cfg(all(feature = "lsp", not(target_arch = "wasm32")))]

use flow::language_server::run_with_io;
use flow::manifest::Registry;
use serde_json::{json, Value as JsonValue};
use std::io::{BufRead, BufReader, Read};

fn request(id: u64, method: &str, params: JsonValue) -> JsonValue {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn notification(method: &str, params: JsonValue) -> JsonValue {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

fn frame(message: JsonValue) -> Vec<u8> {
    let body = serde_json::to_vec(&message).expect("encode LSP message");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

fn decode_frames(bytes: &[u8]) -> Vec<JsonValue> {
    let mut reader = BufReader::new(bytes);
    let mut messages = Vec::new();
    loop {
        let mut content_length = None;
        let mut line = String::new();
        let mut saw_any = false;
        loop {
            line.clear();
            let count = reader.read_line(&mut line).expect("read LSP header");
            if count == 0 {
                break;
            }
            saw_any = true;
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.trim_end_matches(['\r', '\n']).split_once(':') {
                if name.eq_ignore_ascii_case("Content-Length") {
                    content_length = Some(value.trim().parse::<usize>().expect("Content-Length"));
                }
            }
        }
        if !saw_any {
            break;
        }
        let length = content_length.expect("Content-Length header present");
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("read LSP body");
        messages.push(serde_json::from_slice(&body).expect("decode LSP JSON"));
    }
    messages
}

fn run_session(
    registry: Registry,
    init_options: JsonValue,
    uri: &str,
    source: &str,
    requests: Vec<JsonValue>,
) -> Vec<JsonValue> {
    let mut input = frame(request(
        1,
        "initialize",
        json!({ "capabilities": {}, "initializationOptions": init_options }),
    ));
    input.extend(frame(notification(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri, "languageId": "execute-program", "version": 1, "text": source } }),
    )));
    for message in requests {
        input.extend(frame(message));
    }
    input.extend(frame(request(999, "shutdown", JsonValue::Null)));
    input.extend(frame(notification("exit", JsonValue::Null)));

    let mut output = Vec::new();
    run_with_io(input.as_slice(), &mut output, registry).expect("LSP session completes");
    decode_frames(&output)
}

fn response_for<'a>(messages: &'a [JsonValue], id: u64) -> &'a JsonValue {
    &messages
        .iter()
        .find(|message| message["id"] == id)
        .expect("response for request")["result"]
}

fn effect_registry() -> Registry {
    Registry::from_sources(&[
        json!({
            "name": "fixture.read",
            "binary": "fixture-read",
            "parameters": { "path": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "path" }],
            "contract": {
                "version": 1,
                "capabilities": ["filesystem.read"],
                "effects": ["filesystem.read"],
                "output": { "type": "text", "encoding": "raw" }
            }
        })
        .to_string(),
        json!({
            "name": "fixture.send",
            "binary": "fixture-send",
            "parameters": {},
            "arguments": [],
            "contract": {
                "version": 1,
                "capabilities": ["network.smtp"],
                "effects": ["network.smtp"],
                "reversibility": {
                    "network.smtp": { "kind": "irreversible" }
                }
            }
        })
        .to_string(),
        json!({
            "name": "fixture.install",
            "binary": "fixture-install",
            "parameters": {},
            "arguments": [],
            "contract": {
                "version": 1,
                "capabilities": ["package.install"],
                "effects": ["package.install"]
            }
        })
        .to_string(),
    ])
    .expect("fixture registry loads")
}

fn lenses_on_line(lenses: &[JsonValue], line: u64) -> Vec<&str> {
    lenses
        .iter()
        .filter(|lens| lens["range"]["start"]["line"] == line)
        .filter_map(|lens| lens["command"]["title"].as_str())
        .collect()
}

#[test]
fn code_lenses_show_per_step_effects_and_summary_without_policy_header() {
    let uri = "file:///tmp/effect-plan.program";
    let source = concat!(
        "use value \"hello\"\n",
        "then save to \"out.txt\"\n",
        "use value \"world\"\n",
        "then save to \"../escape.txt\"\n",
        "use folder \"sub\"\n",
        "run fixture.read with path \"a.txt\"\n",
        "run fixture.send\n",
        "run fixture.install\n",
        "run \"printf\" with arguments [\"x\"]\n",
        "use environment {\"FOO\": \"bar\"}\n",
    );
    let messages = run_session(
        effect_registry(),
        json!({}),
        uri,
        source,
        vec![request(
            2,
            "textDocument/codeLens",
            json!({ "textDocument": { "uri": uri } }),
        )],
    );
    let lenses = response_for(&messages, 2)
        .as_array()
        .expect("codeLens array");

    // Line 0 carries the document-level effect plan summary, not a step lens for `use value`.
    let line0 = lenses_on_line(lenses, 0);
    assert_eq!(line0.len(), 1, "{lenses:#?}");
    assert!(line0[0].starts_with("effect plan:"), "{line0:?}");
    for expected in [
        "cwd",
        "environment",
        "network",
        "process",
        "reads",
        "system",
        "undeclared",
        "writes",
        "irreversible",
    ] {
        assert!(
            line0[0].contains(expected),
            "summary lens missing `{expected}`: {line0:?}"
        );
    }

    assert_eq!(lenses_on_line(lenses, 1), vec!["writes"], "{lenses:#?}");
    assert!(lenses_on_line(lenses, 2).is_empty(), "{lenses:#?}");
    assert_eq!(
        lenses_on_line(lenses, 3),
        vec!["cwd · writes · escapes cwd"],
        "{lenses:#?}"
    );
    assert_eq!(lenses_on_line(lenses, 4), vec!["cwd"], "{lenses:#?}");
    assert_eq!(
        lenses_on_line(lenses, 5),
        vec!["process · reads (filesystem.read)"],
        "{lenses:#?}"
    );
    assert_eq!(
        lenses_on_line(lenses, 6),
        vec!["network (network.smtp) · process · irreversible"],
        "{lenses:#?}"
    );
    assert_eq!(
        lenses_on_line(lenses, 7),
        vec!["process · system (package.install)"],
        "{lenses:#?}"
    );
    assert_eq!(
        lenses_on_line(lenses, 8),
        vec!["process · undeclared"],
        "{lenses:#?}"
    );
    assert_eq!(
        lenses_on_line(lenses, 9),
        vec!["environment"],
        "{lenses:#?}"
    );
}

#[test]
fn code_lenses_omit_empty_document_and_handle_parse_errors() {
    let uri = "file:///tmp/broken-effect-plan.program";
    let messages = run_session(
        Registry::default(),
        json!({}),
        uri,
        "run\n",
        vec![request(
            2,
            "textDocument/codeLens",
            json!({ "textDocument": { "uri": uri } }),
        )],
    );
    assert_eq!(response_for(&messages, 2), &json!([]));
}

#[cfg(feature = "agent-advisory")]
#[test]
fn policy_header_code_lens_and_hover_report_ok_violations_and_invalid_headers() {
    let uri = "file:///tmp/policy-ok.program";
    let ok_source = concat!(
        "# execute-policy: allow reads\n",
        "run fixture.read with path \"a.txt\"\n",
    );
    let ok_messages = run_session(
        effect_registry(),
        json!({}),
        uri,
        ok_source,
        vec![
            request(
                2,
                "textDocument/codeLens",
                json!({ "textDocument": { "uri": uri } }),
            ),
            request(
                3,
                "textDocument/hover",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } }),
            ),
        ],
    );
    let ok_lenses = response_for(&ok_messages, 2).as_array().unwrap();
    assert_eq!(
        lenses_on_line(ok_lenses, 0),
        vec!["policy: allow reads · ok"],
        "{ok_lenses:#?}"
    );
    assert_eq!(
        lenses_on_line(ok_lenses, 1),
        vec!["process · reads (filesystem.read)"],
        "{ok_lenses:#?}"
    );
    let header_hover = response_for(&ok_messages, 3)["contents"]["value"]
        .as_str()
        .unwrap();
    assert!(header_hover.contains("Policy header"), "{header_hover}");
    assert!(header_hover.contains("`reads`"), "{header_hover}");

    let bad_uri = "file:///tmp/policy-violation.program";
    let bad_source = concat!(
        "# execute-policy: allow reads\n",
        "run fixture.read with path \"a.txt\"\n",
        "then save to \"out.txt\"\n",
    );
    let bad_messages = run_session(
        effect_registry(),
        json!({}),
        bad_uri,
        bad_source,
        vec![
            request(
                2,
                "textDocument/codeLens",
                json!({ "textDocument": { "uri": bad_uri } }),
            ),
            request(
                3,
                "textDocument/hover",
                json!({ "textDocument": { "uri": bad_uri }, "position": { "line": 2, "character": 0 } }),
            ),
        ],
    );
    let bad_lenses = response_for(&bad_messages, 2).as_array().unwrap();
    let header_lens = lenses_on_line(bad_lenses, 0);
    assert_eq!(header_lens.len(), 1, "{bad_lenses:#?}");
    assert!(
        header_lens[0].contains("1 violation: writes"),
        "{header_lens:?}"
    );
    assert_eq!(
        lenses_on_line(bad_lenses, 2),
        vec!["writes · not in policy: writes"],
        "{bad_lenses:#?}"
    );
    let step_hover = response_for(&bad_messages, 3)["contents"]["value"]
        .as_str()
        .unwrap();
    assert!(step_hover.contains("`writes`"), "{step_hover}");
    assert!(step_hover.contains("# execute-policy:"), "{step_hover}");

    let malformed_uri = "file:///tmp/policy-malformed.program";
    let malformed_source = "# execute-policy: bogus\nuse value \"x\"\n";
    let malformed_messages = run_session(
        Registry::default(),
        json!({}),
        malformed_uri,
        malformed_source,
        vec![request(
            2,
            "textDocument/codeLens",
            json!({ "textDocument": { "uri": malformed_uri } }),
        )],
    );
    let malformed_lenses = response_for(&malformed_messages, 2).as_array().unwrap();
    let malformed_header = lenses_on_line(malformed_lenses, 0);
    assert_eq!(malformed_header.len(), 1, "{malformed_lenses:#?}");
    assert!(
        malformed_header[0].starts_with("policy: invalid header"),
        "{malformed_header:?}"
    );

    let dup_uri = "file:///tmp/policy-duplicate.program";
    let dup_source = concat!(
        "# execute-policy: allow reads\n",
        "# execute-policy: allow writes\n",
        "use value \"x\"\n",
    );
    let dup_messages = run_session(
        Registry::default(),
        json!({}),
        dup_uri,
        dup_source,
        vec![request(
            2,
            "textDocument/codeLens",
            json!({ "textDocument": { "uri": dup_uri } }),
        )],
    );
    let dup_lenses = response_for(&dup_messages, 2).as_array().unwrap();
    let dup_header = lenses_on_line(dup_lenses, 0);
    assert_eq!(dup_header.len(), 1, "{dup_lenses:#?}");
    assert!(
        dup_header[0].starts_with("policy: invalid header"),
        "{dup_header:?}"
    );
}

#[test]
fn effect_inlay_hints_are_opt_in_and_independent_of_type_inlay_hints() {
    let uri = "file:///tmp/effect-hints.program";
    let source = concat!(
        "run fixture.read with path \"a.txt\" as content\n",
        "then save to \"out.txt\"\n",
        "run \"printf\" with arguments [\"x\"]\n",
    );
    let full_range = json!({
        "textDocument": { "uri": uri },
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 10, "character": 0 } }
    });

    // Disabled by default.
    let none = run_session(
        effect_registry(),
        json!({}),
        uri,
        source,
        vec![request(2, "textDocument/inlayHint", full_range.clone())],
    );
    assert_eq!(response_for(&none, 2), &json!([]));

    // Type inlay hints alone preserve Wave 11 #485 behavior without effect hints.
    let type_only = run_session(
        effect_registry(),
        json!({ "inlayHints": true }),
        uri,
        source,
        vec![request(2, "textDocument/inlayHint", full_range.clone())],
    );
    let type_hints = response_for(&type_only, 2).as_array().unwrap();
    assert!(
        type_hints.iter().all(|hint| hint["kind"] == 1),
        "expected only binding type hints: {type_hints:#?}"
    );
    assert!(!type_hints.is_empty(), "{type_hints:#?}");

    // Effect inlay hints alone emit end-of-line effect labels with markdown tooltips.
    let effect_only = run_session(
        effect_registry(),
        json!({ "effectInlayHints": true }),
        uri,
        source,
        vec![request(2, "textDocument/inlayHint", full_range.clone())],
    );
    let effect_hints = response_for(&effect_only, 2).as_array().unwrap();
    assert_eq!(effect_hints.len(), 3, "{effect_hints:#?}");
    assert_eq!(effect_hints[0]["position"]["line"], 0);
    assert_eq!(
        effect_hints[0]["label"],
        "process · reads (filesystem.read)"
    );
    assert_eq!(effect_hints[0]["tooltip"]["kind"], "markdown");
    assert_eq!(effect_hints[1]["position"]["line"], 1);
    assert_eq!(effect_hints[1]["label"], "writes");
    assert_eq!(effect_hints[2]["position"]["line"], 2);
    assert_eq!(effect_hints[2]["label"], "process · undeclared");

    // Both options enabled together emit both sets of hints.
    let both = run_session(
        effect_registry(),
        json!({ "inlayHints": true, "effectInlayHints": true }),
        uri,
        source,
        vec![request(2, "textDocument/inlayHint", full_range)],
    );
    let both_hints = response_for(&both, 2).as_array().unwrap();
    assert_eq!(
        both_hints.len(),
        type_hints.len() + effect_hints.len(),
        "{both_hints:#?}"
    );

    // Range filtering trims out-of-range effect hints.
    let ranged = run_session(
        effect_registry(),
        json!({ "effectInlayHints": true }),
        uri,
        source,
        vec![request(
            2,
            "textDocument/inlayHint",
            json!({
                "textDocument": { "uri": uri },
                "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 0 } }
            }),
        )],
    );
    let ranged_hints = response_for(&ranged, 2).as_array().unwrap();
    assert_eq!(ranged_hints.len(), 1, "{ranged_hints:#?}");
    assert_eq!(ranged_hints[0]["position"]["line"], 1);
}

#[cfg(feature = "agent-advisory")]
#[test]
fn effect_inlay_hints_include_policy_header_verdict() {
    let uri = "file:///tmp/effect-hints-policy.program";
    let source = concat!(
        "# execute-policy: allow none\n",
        "use value \"x\"\n",
        "then save to \"out.txt\"\n",
    );
    let messages = run_session(
        effect_registry(),
        json!({ "effectInlayHints": true }),
        uri,
        source,
        vec![request(
            2,
            "textDocument/inlayHint",
            json!({
                "textDocument": { "uri": uri },
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 5, "character": 0 } }
            }),
        )],
    );
    let hints = response_for(&messages, 2).as_array().unwrap();
    assert_eq!(hints.len(), 2, "{hints:#?}");
    assert_eq!(hints[0]["position"]["line"], 0);
    assert_eq!(hints[0]["label"], "policy: 1 violation (writes)");
    assert_eq!(hints[1]["position"]["line"], 2);
    assert_eq!(hints[1]["label"], "writes · not in policy: writes");
}
