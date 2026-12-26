//! Verification suite for GitHub issue #253 (Rubric: raise Developer experience
//! to 8/10 — LSP formatting/navigation/rename/hover/inlay hints/effect code
//! lenses, `check --fix`, `check --json=compact`, `doctor --json`, shell
//! completions, editor grammar, and adopter onboarding docs).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo_file(relative: &str) -> String {
    let path = repo_root().join(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("reading {relative}: {error}"))
}

#[cfg(all(feature = "lsp", not(target_arch = "wasm32")))]
mod lsp_tests {
    use flow::manifest::Registry;
    use serde_json::{json, Value};

    fn request(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn notification(method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "method": method, "params": params })
    }

    fn frame(message: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(message).expect("serializing LSP message");
        let mut framed = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        framed.extend_from_slice(&body);
        framed
    }

    fn decode_frames(mut bytes: &[u8]) -> Vec<Value> {
        let mut messages = Vec::new();
        while !bytes.is_empty() {
            let header_end = bytes
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .expect("LSP frame must contain CRLFCRLF header terminator");
            let headers = std::str::from_utf8(&bytes[..header_end]).expect("UTF-8 LSP headers");
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("Content-Length")
                        .then(|| value.trim().parse::<usize>().expect("valid Content-Length"))
                })
                .expect("LSP frame must include Content-Length");
            let body_start = header_end + 4;
            let body_end = body_start + length;
            assert!(body_end <= bytes.len(), "truncated LSP frame body");
            let message: Value =
                serde_json::from_slice(&bytes[body_start..body_end]).expect("valid LSP JSON body");
            messages.push(message);
            bytes = &bytes[body_end..];
        }
        messages
    }

    fn run_session(messages: &[Value]) -> Vec<Value> {
        let mut input = Vec::new();
        for message in messages {
            input.extend(frame(message));
        }
        let mut output = Vec::new();
        flow::language_server::run_with_io(input.as_slice(), &mut output, Registry::default())
            .expect("LSP session should complete cleanly");
        decode_frames(&output)
    }

    fn response_for(messages: &[Value], id: u64) -> &Value {
        messages
            .iter()
            .find(|message| message.get("id").and_then(Value::as_u64) == Some(id))
            .unwrap_or_else(|| panic!("missing LSP response for id {id}: {messages:#?}"))
    }

    #[test]
    fn lsp_advertises_dx_capabilities_and_handles_formatting_and_code_lenses() {
        let dirty_uri = "file:///tmp/dx_dirty.program";
        let dirty_source = "if true is true\n    run \"printf\" with arguments [\"hi\\n\"]\n";
        let canonical_uri = "file:///tmp/dx_canonical.program";
        let canonical_source = "use value \"hello\"\nthen save to \"out.txt\"\n";

        let messages = run_session(&[
            request(1, "initialize", json!({ "capabilities": {} })),
            notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": dirty_uri,
                        "languageId": "execute-program",
                        "version": 1,
                        "text": dirty_source
                    }
                }),
            ),
            notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": canonical_uri,
                        "languageId": "execute-program",
                        "version": 1,
                        "text": canonical_source
                    }
                }),
            ),
            request(
                2,
                "textDocument/formatting",
                json!({
                    "textDocument": { "uri": dirty_uri },
                    "options": { "tabSize": 2, "insertSpaces": true }
                }),
            ),
            request(
                3,
                "textDocument/formatting",
                json!({
                    "textDocument": { "uri": canonical_uri },
                    "options": { "tabSize": 2, "insertSpaces": true }
                }),
            ),
            request(
                4,
                "textDocument/codeLens",
                json!({ "textDocument": { "uri": canonical_uri } }),
            ),
            request(
                5,
                "textDocument/inlayHint",
                json!({
                    "textDocument": { "uri": canonical_uri },
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 10, "character": 0 }
                    }
                }),
            ),
            request(6, "shutdown", Value::Null),
            notification("exit", Value::Null),
        ]);

        let capabilities = &response_for(&messages, 1)["result"]["capabilities"];
        assert_eq!(capabilities["documentFormattingProvider"], true);
        assert_eq!(capabilities["definitionProvider"], true);
        assert_eq!(capabilities["referencesProvider"], true);
        assert_eq!(capabilities["renameProvider"]["prepareProvider"], true);
        assert_eq!(capabilities["hoverProvider"], true);
        assert_eq!(capabilities["codeLensProvider"]["resolveProvider"], false);
        assert_eq!(capabilities["inlayHintProvider"], true);
        assert!(capabilities["completionProvider"]["triggerCharacters"]
            .as_array()
            .is_some_and(|chars| !chars.is_empty()));
        assert!(capabilities["codeActionProvider"]["codeActionKinds"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "quickfix")));

        let dirty_edits = response_for(&messages, 2)["result"]
            .as_array()
            .expect("formatting returns an array of TextEdits");
        assert_eq!(dirty_edits.len(), 1, "{dirty_edits:#?}");
        assert!(dirty_edits[0]["range"]["start"].is_object());
        assert!(dirty_edits[0]["range"]["end"].is_object());
        assert_eq!(
            dirty_edits[0]["newText"],
            "if true is true\n  run \"printf\" with arguments [\"hi\\n\"]\n"
        );

        let canonical_edits = response_for(&messages, 3)["result"]
            .as_array()
            .expect("formatting returns an array of TextEdits");
        assert!(canonical_edits.is_empty(), "{canonical_edits:#?}");

        let lenses = response_for(&messages, 4)["result"]
            .as_array()
            .expect("codeLens returns an array");
        assert!(!lenses.is_empty(), "expected effect code lenses");
        for lens in lenses {
            assert!(lens["range"].is_object(), "{lens:#?}");
            assert!(
                lens["command"]["title"]
                    .as_str()
                    .is_some_and(|title| !title.is_empty()),
                "{lens:#?}"
            );
        }
        assert!(
            lenses.iter().any(|lens| {
                lens["command"]["title"]
                    .as_str()
                    .is_some_and(|title| title.contains("writes"))
            }),
            "{lenses:#?}"
        );

        let default_hints = response_for(&messages, 5)["result"]
            .as_array()
            .expect("inlayHint returns an array");
        assert!(
            default_hints.is_empty(),
            "inlay hints must remain opt-in: {default_hints:#?}"
        );

        assert_eq!(response_for(&messages, 6)["result"], Value::Null);
    }

    #[test]
    fn lsp_inlay_hints_are_returned_when_opted_in() {
        let uri = "file:///tmp/dx_hints.program";
        let source = "use value \"hello\" as greeting\nrun \"printf\" with arguments [\"%s\\n\", greeting]\n";

        let messages = run_session(&[
            request(
                1,
                "initialize",
                json!({
                    "capabilities": {},
                    "initializationOptions": { "inlayHints": true }
                }),
            ),
            notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": "execute-program",
                        "version": 1,
                        "text": source
                    }
                }),
            ),
            request(
                2,
                "textDocument/inlayHint",
                json!({
                    "textDocument": { "uri": uri },
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 5, "character": 0 }
                    }
                }),
            ),
            request(3, "shutdown", Value::Null),
            notification("exit", Value::Null),
        ]);

        let hints = response_for(&messages, 2)["result"]
            .as_array()
            .expect("inlayHint returns an array");
        assert!(!hints.is_empty(), "expected opted-in inlay hints");
        assert!(hints.iter().all(|hint| {
            hint["position"].is_object()
                && hint["label"]
                    .as_str()
                    .is_some_and(|label| !label.is_empty())
                && hint["kind"] == 1
        }));
    }

    #[test]
    fn lsp_navigation_hover_rename_completion_and_code_action_work() {
        let program_uri = "file:///tmp/dx_nav.program";
        let program_source = "define a program named greet\n  run \"printf\" with arguments [\"hi\\n\"]\nrun program greet\n";
        let empty_uri = "file:///tmp/dx_empty.program";
        let typo_uri = "file:///tmp/dx_typo.program";

        let messages = run_session(&[
            request(1, "initialize", json!({ "capabilities": {} })),
            notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": program_uri,
                        "languageId": "execute-program",
                        "version": 1,
                        "text": program_source
                    }
                }),
            ),
            notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": empty_uri,
                        "languageId": "execute-program",
                        "version": 1,
                        "text": ""
                    }
                }),
            ),
            notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": typo_uri,
                        "languageId": "execute-program",
                        "version": 1,
                        "text": "echo hello\n"
                    }
                }),
            ),
            request(
                2,
                "textDocument/definition",
                json!({
                    "textDocument": { "uri": program_uri },
                    "position": { "line": 2, "character": 12 }
                }),
            ),
            request(
                3,
                "textDocument/references",
                json!({
                    "textDocument": { "uri": program_uri },
                    "position": { "line": 2, "character": 12 },
                    "context": { "includeDeclaration": true }
                }),
            ),
            request(
                4,
                "textDocument/prepareRename",
                json!({
                    "textDocument": { "uri": program_uri },
                    "position": { "line": 2, "character": 12 }
                }),
            ),
            request(
                5,
                "textDocument/rename",
                json!({
                    "textDocument": { "uri": program_uri },
                    "position": { "line": 2, "character": 12 },
                    "newName": "say_hi"
                }),
            ),
            request(
                6,
                "textDocument/hover",
                json!({
                    "textDocument": { "uri": program_uri },
                    "position": { "line": 2, "character": 12 }
                }),
            ),
            request(
                7,
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": empty_uri },
                    "position": { "line": 0, "character": 0 }
                }),
            ),
            request(
                8,
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": typo_uri },
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 4 }
                    },
                    "context": { "diagnostics": [] }
                }),
            ),
            request(9, "shutdown", Value::Null),
            notification("exit", Value::Null),
        ]);

        assert_eq!(
            response_for(&messages, 2)["result"]["range"]["start"]["line"],
            0
        );
        assert_eq!(
            response_for(&messages, 3)["result"]
                .as_array()
                .expect("references array")
                .len(),
            2
        );
        assert_eq!(response_for(&messages, 4)["result"]["placeholder"], "greet");
        let rename_edits = response_for(&messages, 5)["result"]["changes"][program_uri]
            .as_array()
            .expect("rename edits");
        assert_eq!(rename_edits.len(), 2);
        assert!(rename_edits.iter().all(|edit| edit["newText"] == "say_hi"));

        let hover_text = response_for(&messages, 6)["result"]["contents"]["value"]
            .as_str()
            .expect("hover markdown text");
        assert!(hover_text.contains("greet"), "{hover_text}");

        let completion_items = response_for(&messages, 7)["result"]["items"]
            .as_array()
            .expect("completion items");
        assert!(!completion_items.is_empty());

        let actions = response_for(&messages, 8)["result"]
            .as_array()
            .expect("codeAction array");
        assert_eq!(actions.len(), 1, "{actions:#?}");
        assert_eq!(actions[0]["kind"], "quickfix");
        assert_eq!(
            actions[0]["edit"]["changes"][typo_uri][0]["newText"],
            "run \"echo\" with arguments [\"hello\"]"
        );
    }
}

#[test]
fn editor_ecosystem_artifacts_are_present_and_valid() {
    let grammar_js = read_repo_file("editors/tree-sitter-execute/grammar.js");
    assert!(grammar_js.contains("name: \"execute\""));
    assert!(grammar_js.contains("module.exports = grammar("));

    let package_json_text = read_repo_file("editors/tree-sitter-execute/package.json");
    let package_json: serde_json::Value =
        serde_json::from_str(&package_json_text).expect("tree-sitter package.json must parse");
    assert_eq!(package_json["name"], "tree-sitter-execute");
    assert_eq!(package_json["tree-sitter"][0]["scope"], "source.execute");
    assert!(package_json["tree-sitter"][0]["file-types"]
        .as_array()
        .is_some_and(|types| types.iter().any(|item| item == "program")));

    let highlights = read_repo_file("editors/tree-sitter-execute/queries/highlights.scm");
    for capture in ["@comment", "@keyword", "@string", "@function.builtin"] {
        assert!(
            highlights.contains(capture),
            "highlights.scm missing capture `{capture}`"
        );
    }

    let lang_config_text = read_repo_file("editors/vscode/language-configuration.json");
    let lang_config: serde_json::Value =
        serde_json::from_str(&lang_config_text).expect("language-configuration.json must parse");
    assert_eq!(lang_config["comments"]["lineComment"], "#");
    assert!(lang_config["brackets"]
        .as_array()
        .is_some_and(|brackets| !brackets.is_empty()));
    assert!(lang_config["onEnterRules"]
        .as_array()
        .is_some_and(|rules| !rules.is_empty()));

    let linguist = read_repo_file("editors/linguist/languages.yml");
    for needle in [
        "Execute:",
        "\".program\"",
        "tm_scope: source.execute",
        "execute",
    ] {
        assert!(
            linguist.contains(needle),
            "editors/linguist/languages.yml missing `{needle}`"
        );
    }

    let bash = read_repo_file("completions/execute.bash");
    for needle in [
        "_execute()",
        "complete -F _execute execute",
        "--json=compact",
        "--fix",
    ] {
        assert!(
            bash.contains(needle),
            "completions/execute.bash missing `{needle}`"
        );
    }

    let zsh = read_repo_file("completions/_execute");
    for needle in [
        "#compdef execute",
        "_execute_first()",
        "--json=compact",
        "--fix",
    ] {
        assert!(
            zsh.contains(needle),
            "completions/_execute missing `{needle}`"
        );
    }

    let fish = read_repo_file("completions/execute.fish");
    for needle in [
        "__execute_program_file",
        "complete -c execute",
        "-l fix",
        "-l json",
    ] {
        assert!(
            fish.contains(needle),
            "completions/execute.fish missing `{needle}`"
        );
    }
}

#[test]
fn adopter_onboarding_docs_are_present_and_meet_budgets() {
    let readme = read_repo_file("README.md");
    let readme_lines = readme.lines().count();
    assert!(
        readme_lines < 200,
        "README.md must stay under 200 lines, found {readme_lines}"
    );

    for path in [
        "docs/omarchy-quickstart.md",
        "docs/migrating-from-bash.md",
        "docs/case-studies/README.md",
        "docs/stability.md",
        "docs/versioning.md",
    ] {
        let content = read_repo_file(path);
        assert!(!content.trim().is_empty(), "{path} must not be empty");
    }

    let recipes_readme = read_repo_file("docs/recipes/README.md");
    let recipe_dir = repo_root().join("docs/recipes");
    let mut listed_recipes = BTreeSet::new();
    for entry in fs::read_dir(&recipe_dir).expect("listing docs/recipes") {
        let path = entry.expect("reading docs/recipes entry").path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("program") {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("UTF-8 recipe filename")
                .to_owned();
            if recipes_readme.contains(&name) {
                listed_recipes.insert(name);
            }
        }
    }
    assert!(
        listed_recipes.len() >= 25,
        "expected >= 25 recipes listed in docs/recipes/README.md, found {}",
        listed_recipes.len()
    );
}

#[cfg(not(target_arch = "wasm32"))]
mod cli_dx_tests {
    use serde_json::Value;
    use std::fs;
    use std::process::Command;

    fn execute_bin() -> Command {
        Command::new(env!("CARGO_BIN_EXE_execute"))
    }

    #[test]
    fn cli_doctor_json_matches_protocol() {
        let output = execute_bin()
            .args(["doctor", "--json"])
            .output()
            .expect("running execute doctor --json");
        let stdout = String::from_utf8(output.stdout).expect("UTF-8 doctor JSON output");
        let report: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|error| panic!("invalid doctor JSON: {error}\n{stdout}"));

        assert_eq!(report["protocol"], "execute.doctor/1");
        assert_eq!(report["execute_version"], env!("CARGO_PKG_VERSION"));
        let ok = report["ok"].as_bool().expect("doctor ok must be boolean");
        let checks = report["checks"]
            .as_array()
            .expect("doctor checks must be array");
        assert!(!checks.is_empty(), "expected non-empty doctor checks");

        let mut counted = [0u64; 4];
        for check in checks {
            assert!(check["id"].is_string(), "{check:#?}");
            assert!(check["title"].is_string(), "{check:#?}");
            assert!(check["detail"].is_string(), "{check:#?}");
            assert!(check["remedy"].is_string() || check["remedy"].is_null());
            match check["status"].as_str() {
                Some("ok") => counted[0] += 1,
                Some("warn") => counted[1] += 1,
                Some("fail") => counted[2] += 1,
                Some("skipped") => counted[3] += 1,
                other => panic!("unexpected doctor status {other:?}: {check:#?}"),
            }
        }
        assert_eq!(report["counts"]["ok"], counted[0]);
        assert_eq!(report["counts"]["warn"], counted[1]);
        assert_eq!(report["counts"]["fail"], counted[2]);
        assert_eq!(report["counts"]["skipped"], counted[3]);
        assert_eq!(ok, counted[2] == 0);
        assert_eq!(output.status.code(), Some(if ok { 0 } else { 1 }));
    }

    #[test]
    fn cli_check_json_compact_emits_single_line_protocol_document() {
        let dir = tempfile::tempdir().expect("creating temp dir");
        let ok_file = dir.path().join("ok.program");
        fs::write(&ok_file, "use value \"hello\\n\"\n").expect("writing ok.program");

        let ok_output = execute_bin()
            .args([
                "check",
                ok_file.to_str().expect("UTF-8 path"),
                "--json=compact",
            ])
            .output()
            .expect("running execute check --json=compact on valid program");
        assert!(
            ok_output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&ok_output.stderr)
        );
        let ok_stdout = String::from_utf8(ok_output.stdout).expect("UTF-8 compact output");
        let ok_lines: Vec<&str> = ok_stdout.lines().collect();
        assert_eq!(ok_lines.len(), 1, "{ok_stdout}");
        let ok_report: Value = serde_json::from_str(ok_lines[0]).expect("valid compact JSON");
        assert_eq!(ok_report["protocol"], "execute.check/1");
        assert_eq!(ok_report["validation"], "static");
        assert_eq!(ok_report["ok"], true);
        assert!(ok_report.get("path_bytes").is_none());
        assert!(ok_report["diagnostics"]
            .as_array()
            .is_some_and(Vec::is_empty));

        let bad_file = dir.path().join("bad.program");
        fs::write(&bad_file, "echo hello\n").expect("writing bad.program");

        let bad_output = execute_bin()
            .args([
                "check",
                bad_file.to_str().expect("UTF-8 path"),
                "--json=compact",
            ])
            .output()
            .expect("running execute check --json=compact on fixable program");
        assert_eq!(bad_output.status.code(), Some(1));
        let bad_stdout = String::from_utf8(bad_output.stdout).expect("UTF-8 compact output");
        let bad_lines: Vec<&str> = bad_stdout.lines().collect();
        assert_eq!(bad_lines.len(), 1, "{bad_stdout}");
        let bad_report: Value = serde_json::from_str(bad_lines[0]).expect("valid compact JSON");
        assert_eq!(bad_report["protocol"], "execute.check/1");
        assert_eq!(bad_report["ok"], false);
        assert!(bad_report["diagnostics"]
            .as_array()
            .is_some_and(|diagnostics| {
                diagnostics.iter().any(|diagnostic| {
                    diagnostic["code"] == "applet.unknown"
                        && diagnostic["fixes"]
                            .as_array()
                            .is_some_and(|fixes| !fixes.is_empty())
                })
            }));
    }

    #[test]
    fn cli_check_fix_repairs_unknown_applet_command() {
        let dir = tempfile::tempdir().expect("creating temp dir");
        let program = dir.path().join("fixme.program");
        fs::write(&program, "echo hello\n").expect("writing fixme.program");

        let output = execute_bin()
            .args(["check", program.to_str().expect("UTF-8 path"), "--fix"])
            .output()
            .expect("running execute check --fix");
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let repaired = fs::read_to_string(&program).expect("reading repaired program");
        assert_eq!(repaired.trim(), "run \"echo\" with arguments [\"hello\"]");
    }
}
