#![cfg(feature = "lsp")]

use flow::language_server::run_with_io;
use flow::manifest::Registry;
use serde_json::{json, Value as JsonValue};

fn request(id: u64, method: &str, params: JsonValue) -> JsonValue {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn frame(message: JsonValue) -> Vec<u8> {
    let body = serde_json::to_vec(&message).unwrap();
    let mut result = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    result.extend_from_slice(&body);
    result
}

fn decode_frames(mut bytes: &[u8]) -> Vec<JsonValue> {
    let mut messages = Vec::new();
    while !bytes.is_empty() {
        let header_end = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("frame header");
        let header = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let length: usize = header
            .strip_prefix("Content-Length: ")
            .expect("content length header")
            .trim()
            .parse()
            .unwrap();
        let body_start = header_end + 4;
        let body = &bytes[body_start..body_start + length];
        messages.push(serde_json::from_slice(body).unwrap());
        bytes = &bytes[body_start + length..];
    }
    messages
}

/// Runs the stdio server over one open document, asks for its inlay hints over the
/// whole document, and returns the hints answered for it.
fn inlay_hint_response(source: &str, initialization_options: Option<JsonValue>) -> JsonValue {
    let uri = "file:///tmp/issue_485_hints.program";
    let mut initialize = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
    if let Some(options) = initialization_options {
        initialize["params"]["initializationOptions"] = options;
    }
    let mut input = frame(initialize);
    input.extend(frame(json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": uri, "languageId": "execute-program", "version": 1, "text": source } }
    })));
    input.extend(frame(request(
        2,
        "textDocument/inlayHint",
        json!({
            "textDocument": { "uri": uri },
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 100, "character": 0 } }
        }),
    )));
    input.extend(frame(request(3, "shutdown", JsonValue::Null)));
    input.extend(frame(json!({ "jsonrpc": "2.0", "method": "exit" })));

    let mut output = Vec::new();
    run_with_io(input.as_slice(), &mut output, Registry::default()).unwrap();
    let messages = decode_frames(&output);
    messages
        .iter()
        .find(|message| message["id"] == 2)
        .expect("inlay hint response")["result"]
        .clone()
}

const PROGRAM: &str =
    "run \"false\" and keep status as code\nrun \"printf\" with arguments [\"x\"] as message\n";

#[test]
fn keep_status_binding_gets_an_integer_hint_after_its_name_when_the_client_opts_in() {
    let hints = inlay_hint_response(PROGRAM, Some(json!({ "inlayHints": true })));
    let hints = hints.as_array().expect("hint array");
    assert_eq!(
        hints.len(),
        1,
        "only the keep status binding is hinted: {hints:?}"
    );
    let hint = &hints[0];
    assert_eq!(hint["label"], "integer");
    assert_eq!(hint["position"]["line"], 0);
    // The line `run "false" and keep status as code` ends after `code`, at column 35.
    assert_eq!(hint["position"]["character"], 35);
}

#[test]
fn no_hints_are_returned_when_the_client_did_not_opt_in() {
    let hints = inlay_hint_response(PROGRAM, None);
    assert_eq!(hints, json!([]));
    let hints = inlay_hint_response(PROGRAM, Some(json!({ "inlayHints": false })));
    assert_eq!(hints, json!([]));
}

#[test]
fn results_without_a_known_static_type_get_no_hint() {
    let source = "run \"printf\" with arguments [\"x\"] as message\n";
    let hints = inlay_hint_response(source, Some(json!({ "inlayHints": true })));
    assert_eq!(hints, json!([]));
}

fn run_session(
    source: &str,
    initialization_options: Option<JsonValue>,
    requests: Vec<(u64, &str, JsonValue)>,
    registry: Registry,
) -> Vec<JsonValue> {
    let uri = "file:///tmp/issue_485_bindings.program";
    let mut initialize = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
    if let Some(options) = initialization_options {
        initialize["params"]["initializationOptions"] = options;
    }
    let mut input = frame(initialize);
    input.extend(frame(json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": uri, "languageId": "execute-program", "version": 1, "text": source } }
    })));
    let mut next_id = 2u64;
    for (id, method, params) in requests {
        input.extend(frame(request(id, method, params)));
        next_id = next_id.max(id + 1);
    }
    input.extend(frame(request(next_id, "shutdown", JsonValue::Null)));
    input.extend(frame(json!({ "jsonrpc": "2.0", "method": "exit" })));

    let mut output = Vec::new();
    run_with_io(input.as_slice(), &mut output, registry).unwrap();
    decode_frames(&output)
}

fn response_for<'a>(messages: &'a [JsonValue], id: u64) -> &'a JsonValue {
    messages
        .iter()
        .find(|message| message["id"] == id)
        .unwrap_or_else(|| panic!("missing response for id {id}: {messages:?}"))
}

fn span_triples(locations: &JsonValue) -> Vec<(u64, u64, u64)> {
    locations
        .as_array()
        .expect("array of locations/edits")
        .iter()
        .map(|item| {
            let range = &item["range"];
            (
                range["start"]["line"].as_u64().unwrap(),
                range["start"]["character"].as_u64().unwrap(),
                range["end"]["character"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn typed_registry() -> Registry {
    Registry::from_sources(&[
        json!({
            "name": "text.replace",
            "binary": "text-replace",
            "description": "Replace occurrences of old with new.",
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": { "kind": "oneshot" },
                "output": { "type": "text", "encoding": "raw" },
                "capabilities": [],
                "effects": []
            },
            "parameters": {
                "text": { "type": "string", "description": "Input text." },
                "old": { "type": "string", "required": true },
                "new": { "type": "string", "required": true }
            },
            "arguments": []
        })
        .to_string(),
        json!({
            "name": "demo.classify",
            "binary": "demo-classify",
            "description": "Classify text against closed labels.",
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": { "kind": "oneshot" },
                "output": {
                    "type": "record",
                    "encoding": "json",
                    "fields": {
                        "label": { "type": "text" },
                        "confidence": { "type": "number" }
                    },
                    "required": ["label", "confidence"],
                    "enum_from_parameter": { "label": "labels" }
                },
                "capabilities": [],
                "effects": []
            },
            "parameters": {
                "text": { "type": "string", "required": true },
                "labels": { "type": "list", "items": "string", "required": true }
            },
            "arguments": []
        })
        .to_string(),
    ])
    .unwrap()
}

#[test]
fn definition_resolves_accept_use_value_loop_catch_take_and_program() {
    let uri = "file:///tmp/issue_485_bindings.program";
    let source = concat!(
        "accept msg as text\n",
        "define a program named helper\n",
        "  accept item as text\n",
        "  run text.replace with text item and old \"a\" and new \"b\" as cleaned\n",
        "use value [1, 2] as nums\n",
        "for each entry in nums\n",
        "  use value entry as copied\n",
        "run program helper with item msg as out\n",
        "try\n",
        "  run \"false\"\n",
        "catch problem\n",
        "  use value problem as saved_err\n",
        "  take text at \"/label\" from saved_err as extracted\n",
    );
    let messages = run_session(
        source,
        None,
        vec![
            // `item` on line 3 -> `accept item` on line 2.
            (
                2,
                "textDocument/definition",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 3, "character": 29 } }),
            ),
            // `entry` on line 6 -> `for each entry` on line 5.
            (
                3,
                "textDocument/definition",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 6, "character": 12 } }),
            ),
            // `problem` on line 11 -> `catch problem` on line 10.
            (
                4,
                "textDocument/definition",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 11, "character": 12 } }),
            ),
            // `helper` on line 7 -> `define a program named helper` on line 1.
            (
                5,
                "textDocument/definition",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 7, "character": 12 } }),
            ),
            // `msg` on line 7 -> `accept msg` on line 0.
            (
                6,
                "textDocument/definition",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 7, "character": 29 } }),
            ),
            // `saved_err` on line 12 -> `as saved_err` on line 11 (inside catch scope).
            (
                7,
                "textDocument/definition",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 12, "character": 29 } }),
            ),
        ],
        typed_registry(),
    );

    assert_eq!(
        response_for(&messages, 2)["result"]["range"]["start"],
        json!({ "line": 2, "character": 9 })
    );
    assert_eq!(
        response_for(&messages, 3)["result"]["range"]["start"],
        json!({ "line": 5, "character": 9 })
    );
    assert_eq!(
        response_for(&messages, 4)["result"]["range"]["start"],
        json!({ "line": 10, "character": 6 })
    );
    assert_eq!(
        response_for(&messages, 5)["result"]["range"]["start"],
        json!({ "line": 1, "character": 23 })
    );
    assert_eq!(
        response_for(&messages, 6)["result"]["range"]["start"],
        json!({ "line": 0, "character": 7 })
    );
    assert_eq!(
        response_for(&messages, 7)["result"]["range"]["start"],
        json!({ "line": 11, "character": 23 })
    );
}

#[test]
fn references_isolate_scopes_and_skip_literals_comments_and_parameter_keys() {
    let uri = "file:///tmp/issue_485_bindings.program";
    let source = concat!(
        "use value \"hi\" as text\n",
        "run text.replace with text text and old \"text\" and new \"x\" # text comment\n",
        "for each item in [\"a\", \"b\"]\n",
        "  run text.replace with text item and old \"a\" and new \"b\"\n",
        "for each item in [\"c\", \"d\"]\n",
        "  run text.replace with text item and old \"c\" and new \"d\"\n",
    );
    let messages = run_session(
        source,
        None,
        vec![
            // `text` binding (decl at line 0 col 18..22, value ref at line 1 col 27..31, skipping param key at col 22..26).
            (
                2,
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": 1, "character": 27 },
                    "context": { "includeDeclaration": true }
                }),
            ),
            // Same query with includeDeclaration: false.
            (
                3,
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": 1, "character": 27 },
                    "context": { "includeDeclaration": false }
                }),
            ),
            // First loop's `item` must NOT include the second loop's `item`.
            (
                4,
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": 3, "character": 29 },
                    "context": { "includeDeclaration": true }
                }),
            ),
            // Second loop's `item` must NOT include the first loop's `item`.
            (
                5,
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": 5, "character": 29 },
                    "context": { "includeDeclaration": true }
                }),
            ),
        ],
        typed_registry(),
    );

    assert_eq!(
        span_triples(&response_for(&messages, 2)["result"]),
        vec![(0, 18, 22), (1, 27, 31)]
    );
    assert_eq!(
        span_triples(&response_for(&messages, 3)["result"]),
        vec![(1, 27, 31)]
    );
    assert_eq!(
        span_triples(&response_for(&messages, 4)["result"]),
        vec![(2, 9, 13), (3, 29, 33)]
    );
    assert_eq!(
        span_triples(&response_for(&messages, 5)["result"]),
        vec![(4, 9, 13), (5, 29, 33)]
    );
}

#[test]
fn prepare_rename_and_rename_validate_keywords_collisions_and_sibling_scopes() {
    let uri = "file:///tmp/issue_485_bindings.program";
    let source = concat!(
        "use value \"hi\" as verdict\n",
        "use value \"ok\" as other\n",
        "run text.replace with text verdict and old \"h\" and new \"H\"\n",
        "for each item in [\"a\"]\n",
        "  run text.replace with text item and old \"a\" and new \"b\"\n",
        "for each entry in [\"c\"]\n",
        "  run text.replace with text entry and old \"c\" and new \"d\"\n",
    );
    let messages = run_session(
        source,
        None,
        vec![
            (
                2,
                "textDocument/prepareRename",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 2, "character": 27 } }),
            ),
            // Valid rename of `verdict` -> `outcome`.
            (
                3,
                "textDocument/rename",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 2, "character": 27 }, "newName": "outcome" }),
            ),
            // Reserved keyword refusal (`run`, `if`, `for`).
            (
                4,
                "textDocument/rename",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 2, "character": 27 }, "newName": "run" }),
            ),
            // Collision with existing binding in same scope.
            (
                5,
                "textDocument/rename",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 2, "character": 27 }, "newName": "other" }),
            ),
            // Shadowing outer binding from inside a loop is refused.
            (
                6,
                "textDocument/rename",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 4, "character": 29 }, "newName": "verdict" }),
            ),
            // Renaming inside a sibling loop to another sibling loop's name is allowed.
            (
                7,
                "textDocument/rename",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 4, "character": 29 }, "newName": "entry" }),
            ),
        ],
        typed_registry(),
    );

    assert_eq!(
        response_for(&messages, 2)["result"]["placeholder"],
        "verdict"
    );
    let edits = &response_for(&messages, 3)["result"]["changes"][uri];
    assert_eq!(span_triples(edits), vec![(0, 18, 25), (2, 27, 34)]);
    assert!(edits
        .as_array()
        .unwrap()
        .iter()
        .all(|edit| edit["newText"] == "outcome"));

    assert!(response_for(&messages, 4)["result"].is_null());
    assert!(response_for(&messages, 4)["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .contains("reserved keyword"));

    assert!(response_for(&messages, 5)["result"].is_null());
    assert!(response_for(&messages, 5)["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .contains("already introduced"));

    assert!(response_for(&messages, 6)["result"].is_null());
    assert!(response_for(&messages, 6)["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .contains("shadow"));

    let sibling_edits = &response_for(&messages, 7)["result"]["changes"][uri];
    assert_eq!(span_triples(sibling_edits), vec![(3, 9, 13), (4, 29, 33)]);
}

#[test]
fn hover_and_inlay_hints_show_inferred_types_closed_sets_and_readable_applet_signature() {
    let uri = "file:///tmp/issue_485_bindings.program";
    let source = concat!(
        "accept msg as text with default \"hi\" described as \"Message text\"\n",
        "use value 3.5 as ratio\n",
        "use value [1, 2] as nums\n",
        "run demo.classify with text msg and labels [\"spam\", \"ham\"] as raw\n",
        "then parse json as verdict\n",
        "take text at \"/label\" from verdict as label\n",
        "run text.replace with text msg and old \"h\" and new \"H\" as replaced\n",
        "for each num in nums\n",
        "  use value num as current\n",
    );
    let messages = run_session(
        source,
        Some(json!({ "inlayHints": true })),
        vec![
            (
                2,
                "textDocument/hover",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 7 } }),
            ),
            (
                3,
                "textDocument/hover",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 17 } }),
            ),
            (
                4,
                "textDocument/hover",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 4, "character": 19 } }),
            ),
            (
                5,
                "textDocument/hover",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 5, "character": 38 } }),
            ),
            (
                6,
                "textDocument/hover",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 6, "character": 6 } }),
            ),
            (
                7,
                "textDocument/inlayHint",
                json!({
                    "textDocument": { "uri": uri },
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 50, "character": 0 } }
                }),
            ),
        ],
        typed_registry(),
    );

    let input_hover = response_for(&messages, 2)["result"]["contents"]["value"]
        .as_str()
        .unwrap();
    assert!(input_hover.contains("Type: text."), "{input_hover}");
    assert!(input_hover.contains("Default: `\"hi\"`."), "{input_hover}");
    assert!(input_hover.contains("Message text"), "{input_hover}");

    let ratio_hover = response_for(&messages, 3)["result"]["contents"]["value"]
        .as_str()
        .unwrap();
    assert!(ratio_hover.contains("Type: number."), "{ratio_hover}");

    let verdict_hover = response_for(&messages, 4)["result"]["contents"]["value"]
        .as_str()
        .unwrap();
    assert!(
        verdict_hover.contains("record {confidence: number, label: text}"),
        "{verdict_hover}"
    );

    let label_hover = response_for(&messages, 5)["result"]["contents"]["value"]
        .as_str()
        .unwrap();
    assert!(label_hover.contains("Type: text."), "{label_hover}");
    assert!(
        label_hover.contains("Allowed values: \"spam\", \"ham\"."),
        "{label_hover}"
    );

    let applet_hover = response_for(&messages, 6)["result"]["contents"]["value"]
        .as_str()
        .unwrap();
    assert!(
        applet_hover.contains("text.replace(new: string, old: string, text?: string) -> text"),
        "{applet_hover}"
    );
    assert!(
        !applet_hover.contains("parameters_schema"),
        "{applet_hover}"
    );

    let hints = response_for(&messages, 7)["result"].as_array().unwrap();
    let label_for_line = |line: u64| {
        hints
            .iter()
            .find(|hint| hint["position"]["line"] == line)
            .and_then(|hint| hint["label"].as_str())
    };
    assert_eq!(label_for_line(1), Some("number"), "{hints:?}");
    assert_eq!(label_for_line(2), Some("list of integer"), "{hints:?}");
    assert_eq!(
        label_for_line(5),
        Some("text (\"spam\" | \"ham\")"),
        "{hints:?}"
    );
    assert_eq!(label_for_line(6), Some("text"), "{hints:?}");
    assert_eq!(label_for_line(7), Some("integer"), "{hints:?}");
    assert_eq!(label_for_line(8), Some("integer"), "{hints:?}");
}

#[test]
fn formatting_capability_is_advertised_and_formats_documents() {
    let uri = "file:///tmp/issue_485_bindings.program";
    let unformatted = "use value 42 as answer   \n\n\nuse value 7 as next\n";
    let messages = run_session(
        unformatted,
        None,
        vec![(
            2,
            "textDocument/formatting",
            json!({
                "textDocument": { "uri": uri },
                "options": { "tabSize": 2, "insertSpaces": true }
            }),
        )],
        Registry::default(),
    );

    assert_eq!(
        response_for(&messages, 1)["result"]["capabilities"]["documentFormattingProvider"],
        true
    );
    let edits = response_for(&messages, 2)["result"].as_array().unwrap();
    assert_eq!(edits.len(), 1, "{edits:?}");
    assert_eq!(
        edits[0]["newText"],
        "use value 42 as answer\n\nuse value 7 as next\n"
    );
}
