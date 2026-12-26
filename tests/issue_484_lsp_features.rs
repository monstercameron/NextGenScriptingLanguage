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

fn run_session(
    init_params: JsonValue,
    open_docs: &[(&str, &str)],
    requests: Vec<(u64, &str, JsonValue)>,
    registry: Registry,
) -> Vec<JsonValue> {
    let mut input = frame(request(1, "initialize", init_params));
    for (uri, text) in open_docs {
        input.extend(frame(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "execute-program",
                    "version": 1,
                    "text": text
                }
            }
        })));
    }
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

#[derive(Debug, PartialEq, Eq)]
struct DecodedToken<'a> {
    line: usize,
    start_utf16: usize,
    len_utf16: usize,
    text: String,
    token_type: &'a str,
    modifiers: u32,
}

fn decode_semantic_tokens<'a>(
    source: &str,
    legend_types: &'a [String],
    data: &[u32],
) -> Vec<DecodedToken<'a>> {
    assert_eq!(data.len() % 5, 0, "semantic tokens must come in 5-tuples");
    let lines: Vec<&str> = source.split('\n').collect();
    let mut tokens = Vec::new();
    let mut line = 0usize;
    let mut start = 0usize;
    for chunk in data.chunks_exact(5) {
        let delta_line = chunk[0] as usize;
        let delta_start = chunk[1] as usize;
        let len = chunk[2] as usize;
        let token_type = chunk[3] as usize;
        let modifiers = chunk[4];
        if delta_line > 0 {
            line += delta_line;
            start = delta_start;
        } else {
            start += delta_start;
        }
        let line_text = lines[line].strip_suffix('\r').unwrap_or(lines[line]);
        let utf16: Vec<u16> = line_text.encode_utf16().collect();
        let text = String::from_utf16(&utf16[start..start + len]).unwrap();
        tokens.push(DecodedToken {
            line,
            start_utf16: start,
            len_utf16: len,
            text,
            token_type: legend_types[token_type].as_str(),
            modifiers,
        });
    }
    tokens
}

fn demo_registry() -> Registry {
    Registry::from_sources(&[json!({
        "name": "demo.greet",
        "binary": "demo-greet",
        "description": "Formats a greeting message.",
        "parameters": {
            "name": { "type": "string", "required": true, "description": "Recipient name." },
            "greeting": { "type": "string", "description": "Greeting prefix." },
            "loud": { "type": "boolean" }
        },
        "arguments": []
    })
    .to_string()])
    .unwrap()
}

#[test]
fn semantic_tokens_advertise_legend_and_classify_execute_tokens() {
    let uri = "file:///tmp/issue_484_semantic.program";
    let source = concat!(
        "accept msg as text\n",
        "define a program named helper\n",
        "  run text.trim with text msg as trimmed # strip spaces\n",
        "use value 42 as count\n",
        "run program helper\n",
    );
    let messages = run_session(
        JsonValue::Null,
        &[(uri, source)],
        vec![
            (
                2,
                "textDocument/semanticTokens/full",
                json!({ "textDocument": { "uri": uri } }),
            ),
            (
                3,
                "textDocument/semanticTokens/full",
                json!({ "textDocument": { "uri": "file:///tmp/missing.program" } }),
            ),
        ],
        Registry::default(),
    );

    let init = response_for(&messages, 1);
    let legend = &init["result"]["capabilities"]["semanticTokensProvider"]["legend"];
    assert_eq!(
        legend["tokenTypes"],
        json!([
            "keyword",
            "string",
            "number",
            "variable",
            "function",
            "parameter",
            "operator",
            "comment"
        ])
    );
    assert_eq!(
        legend["tokenModifiers"],
        json!(["executeApplet", "executeBinding"])
    );
    assert_eq!(
        init["result"]["capabilities"]["semanticTokensProvider"]["full"],
        true
    );

    let legend_types: Vec<String> = legend["tokenTypes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    let data: Vec<u32> = response_for(&messages, 2)["result"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_u64().unwrap() as u32)
        .collect();
    let tokens = decode_semantic_tokens(source, &legend_types, &data);

    let find = |line: usize, text: &str| {
        tokens
            .iter()
            .find(|token| token.line == line && token.text == text)
            .unwrap_or_else(|| panic!("missing token ({line}, {text:?}) in {tokens:?}"))
    };

    // Line 0: `accept msg as text` -> `text` is a type keyword, `msg` is a binding.
    assert_eq!(find(0, "accept").token_type, "keyword");
    assert_eq!(find(0, "msg").token_type, "variable");
    assert_eq!(find(0, "msg").modifiers, 1 << 1);
    assert_eq!(find(0, "text").token_type, "keyword");

    // Line 1: `define a program named helper` -> `helper` is a function.
    assert_eq!(find(1, "helper").token_type, "function");

    // Line 2: `run text.trim with text msg as trimmed # strip spaces`
    // Applet gets function + executeApplet modifier; `text` here is a parameter!
    assert_eq!(find(2, "text.trim").token_type, "function");
    assert_eq!(find(2, "text.trim").modifiers, 1 << 0);
    assert_eq!(find(2, "text").token_type, "parameter");
    assert_eq!(find(2, "msg").token_type, "variable");
    assert_eq!(find(2, "msg").modifiers, 1 << 1);
    assert_eq!(find(2, "trimmed").token_type, "variable");
    assert_eq!(find(2, "trimmed").modifiers, 1 << 1);
    assert_eq!(find(2, "# strip spaces").token_type, "comment");

    // Line 3: numeric literal.
    assert_eq!(find(3, "42").token_type, "number");

    // Line 4: reusable program call.
    assert_eq!(find(4, "helper").token_type, "function");

    // Missing document returns an empty token array.
    assert_eq!(response_for(&messages, 3)["result"]["data"], json!([]));
}

#[test]
fn signature_help_resolves_applet_and_program_parameters_and_active_index() {
    let uri = "file:///tmp/issue_484_sig.program";
    let line0 = "define a program named greet_user";
    let line1 = "  accept person as text";
    let line2 = "  accept title as text with default \"Mx\"";
    let line3 = "  use value person";
    let line4 = "run demo.greet with name \"Alice\" and greeting \"Hi\"";
    let line5 = "run demo.greet with name \"Alice\" and ";
    let line6 = "run program greet_user with person \"Bob\" and title \"Dr\"";
    let line7 = "run \"printf\" with arguments [\"hi\"]";
    let line8 = "use value \"plain\"";
    let source = format!(
        "{line0}\n{line1}\n{line2}\n{line3}\n{line4}\n{line5}\n{line6}\n{line7}\n{line8}\n"
    );

    let messages = run_session(
        JsonValue::Null,
        &[(uri, &source)],
        vec![
            // Cursor on `name` value ("Alice") -> activeParameter 0 (required `name`).
            (
                2,
                "textDocument/signatureHelp",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 4, "character": 28 } }),
            ),
            // Cursor on `greeting` value ("Hi") -> activeParameter 1 (`greeting` comes before `loud`).
            (
                3,
                "textDocument/signatureHelp",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 4, "character": 48 } }),
            ),
            // Cursor right after `and ` -> next unsupplied parameter (`greeting`, index 1).
            (
                4,
                "textDocument/signatureHelp",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 5, "character": line5.len() } }),
            ),
            // Reusable program call on second parameter (`title`, index 1).
            (
                5,
                "textDocument/signatureHelp",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 6, "character": line6.len() } }),
            ),
            // Direct executable call -> `arguments`.
            (
                6,
                "textDocument/signatureHelp",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 7, "character": line7.len() } }),
            ),
            // Non-invocation line -> null.
            (
                7,
                "textDocument/signatureHelp",
                json!({ "textDocument": { "uri": uri }, "position": { "line": 8, "character": 5 } }),
            ),
        ],
        demo_registry(),
    );

    let init = response_for(&messages, 1);
    assert!(init["result"]["capabilities"]["signatureHelpProvider"].is_object());

    let sig0 = &response_for(&messages, 2)["result"];
    assert_eq!(sig0["activeSignature"], 0);
    assert_eq!(sig0["activeParameter"], 0);
    let params = sig0["signatures"][0]["parameters"].as_array().unwrap();
    assert_eq!(params.len(), 3, "params: {params:?}");
    assert_eq!(params[0]["label"], "name: string");
    assert_eq!(params[1]["label"], "greeting?: string");
    assert_eq!(params[2]["label"], "loud?: boolean");

    let sig1 = &response_for(&messages, 3)["result"];
    assert_eq!(sig1["activeParameter"], 1);

    let sig_after_and = &response_for(&messages, 4)["result"];
    assert_eq!(sig_after_and["activeParameter"], 1);

    let sig_prog = &response_for(&messages, 5)["result"];
    assert_eq!(sig_prog["activeParameter"], 1);
    assert_eq!(
        sig_prog["signatures"][0]["parameters"][0]["label"],
        "person: text"
    );
    assert_eq!(
        sig_prog["signatures"][0]["parameters"][1]["label"],
        "title?: text"
    );

    let sig_direct = &response_for(&messages, 6)["result"];
    assert_eq!(sig_direct["activeParameter"], 0);
    assert_eq!(
        sig_direct["signatures"][0]["parameters"][0]["label"],
        "arguments: list"
    );

    assert_eq!(response_for(&messages, 7)["result"], JsonValue::Null);
}

#[test]
fn workspace_symbol_searches_open_and_disk_program_files() {
    let dir = tempfile::tempdir().unwrap();
    let root_uri = url::Url::from_file_path(dir.path()).unwrap();
    let open_path = dir.path().join("open.program");
    let open_uri = url::Url::from_file_path(&open_path).unwrap();
    let disk_path = dir.path().join("indexed.program");

    let open_source = concat!(
        "accept target_env as text\n",
        "define a program named deploy_app\n",
        "  use value target_env\n",
        "fetch_step: use value \"ok\"\n",
        "if true is true\n",
        "  hidden_nested_label: use value \"inside\"\n",
        "run program deploy_app\n",
    );
    let disk_source = concat!(
        "accept deploy_region as text\n",
        "define a program named rollback_app\n",
        "  use value deploy_region\n",
        "deploy_label: run program rollback_app\n",
    );
    std::fs::write(&disk_path, disk_source).unwrap();

    let messages = run_session(
        json!({ "rootUri": root_uri.as_str(), "capabilities": {} }),
        &[(open_uri.as_str(), open_source)],
        vec![
            (2, "workspace/symbol", json!({ "query": "deploy" })),
            (3, "workspace/symbol", json!({ "query": "FETCH" })),
            (4, "workspace/symbol", json!({ "query": "" })),
        ],
        Registry::default(),
    );

    let init = response_for(&messages, 1);
    assert_eq!(
        init["result"]["capabilities"]["workspaceSymbolProvider"],
        true
    );

    let deploy = response_for(&messages, 2)["result"].as_array().unwrap();
    let deploy_names: Vec<(&str, u64)> = deploy
        .iter()
        .map(|item| {
            (
                item["name"].as_str().unwrap(),
                item["kind"].as_u64().unwrap(),
            )
        })
        .collect();
    assert!(
        deploy_names.contains(&("deploy_app", 12)),
        "{deploy_names:?}"
    );
    assert!(
        deploy_names.contains(&("deploy_region", 13)),
        "{deploy_names:?}"
    );
    assert!(
        deploy_names.contains(&("deploy_label", 20)),
        "{deploy_names:?}"
    );

    let fetch = response_for(&messages, 3)["result"].as_array().unwrap();
    assert_eq!(fetch.len(), 1, "{fetch:?}");
    assert_eq!(fetch[0]["name"], "fetch_step");
    assert_eq!(fetch[0]["kind"], 20);
    assert_eq!(fetch[0]["location"]["uri"], open_uri.as_str());

    let all = response_for(&messages, 4)["result"].as_array().unwrap();
    let all_names: Vec<&str> = all
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert!(all_names.contains(&"target_env"), "{all_names:?}");
    assert!(all_names.contains(&"rollback_app"), "{all_names:?}");
    assert!(
        !all_names.contains(&"hidden_nested_label"),
        "nested labels should not appear as top-level workspace symbols: {all_names:?}"
    );
}

#[test]
fn document_symbol_includes_nested_bindings_and_labels_in_control_blocks() {
    let uri = "file:///tmp/issue_484_nested_symbols.program";
    let source = concat!(
        "if true is true\n",
        "  use value \"hi\" as inside_if\n",
        "  step_in_if: use value inside_if\n",
        "for each item in [\"a\", \"b\"]\n",
        "  use value item as inside_for\n",
        "while true is false\n",
        "  use value \"never\" as inside_while\n",
        "try\n",
        "  use value \"safe\" as inside_try\n",
        "catch err\n",
        "  use value err as inside_catch\n",
    );

    let messages = run_session(
        JsonValue::Null,
        &[(uri, source)],
        vec![(
            2,
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
        )],
        Registry::default(),
    );

    let symbols = response_for(&messages, 2)["result"].as_array().unwrap();
    assert_eq!(symbols.len(), 4, "symbols: {symbols:?}");

    fn child_names(block: &JsonValue) -> Vec<&str> {
        block["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|child| child["name"].as_str().unwrap())
            .collect()
    }

    assert_eq!(child_names(&symbols[0]), vec!["inside_if", "step_in_if"]);
    assert_eq!(child_names(&symbols[1]), vec!["item", "inside_for"]);
    assert_eq!(child_names(&symbols[2]), vec!["inside_while"]);
    assert_eq!(
        child_names(&symbols[3]),
        vec!["inside_try", "err", "inside_catch"]
    );
}

#[test]
fn document_link_resolves_read_literal_paths_alongside_run_program_file() {
    let dir = tempfile::tempdir().unwrap();
    let child = dir.path().join("child.program");
    let data = dir.path().join("input.txt");
    let notes = dir.path().join("notes.md");
    std::fs::write(&child, "use value \"child\"\n").unwrap();
    std::fs::write(&data, "hello\n").unwrap();
    std::fs::write(&notes, "notes\n").unwrap();
    let main = dir.path().join("main.program");
    let main_uri = url::Url::from_file_path(&main).unwrap();

    let source = concat!(
        "read \"input.txt\" as raw_input\n",
        "load_notes: read file \"notes.md\" as doc_notes\n",
        "read \"missing.txt\" as nope\n",
        "read from stdin as piped\n",
        "run program file \"child.program\"\n",
    );

    let messages = run_session(
        JsonValue::Null,
        &[(main_uri.as_str(), source)],
        vec![(
            2,
            "textDocument/documentLink",
            json!({ "textDocument": { "uri": main_uri.as_str() } }),
        )],
        Registry::default(),
    );

    let links = response_for(&messages, 2)["result"].as_array().unwrap();
    assert_eq!(links.len(), 3, "links: {links:?}");

    let data_uri = url::Url::from_file_path(&data).unwrap();
    assert_eq!(links[0]["target"], json!(data_uri.as_str()));
    assert_eq!(
        links[0]["range"]["start"],
        json!({ "line": 0, "character": 6 })
    );
    assert_eq!(
        links[0]["range"]["end"],
        json!({ "line": 0, "character": 15 })
    );

    let notes_uri = url::Url::from_file_path(&notes).unwrap();
    assert_eq!(links[1]["target"], json!(notes_uri.as_str()));
    assert_eq!(
        links[1]["range"]["start"],
        json!({ "line": 1, "character": 23 })
    );
    assert_eq!(
        links[1]["range"]["end"],
        json!({ "line": 1, "character": 31 })
    );

    let child_uri = url::Url::from_file_path(&child).unwrap();
    assert_eq!(links[2]["target"], json!(child_uri.as_str()));
}
