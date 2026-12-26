//! Issue #490: example graph programs declare their module catalogs via
//! `# execute-modules:`, and the LSP merges declared relative catalogs
//! without shadowing shipped applets or escaping the program/workspace root.

use flow::manifest::{execute_modules_header, resolve_execute_modules_dir};
use std::fs;
use std::path::Path;

fn example_path(relative: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

#[test]
fn graph_runtime_example_declares_valid_catalog_header() {
    let program = example_path("examples/composition/graph-runtime/graph.program");
    let source = fs::read_to_string(&program).expect("read graph.program");
    let relative = execute_modules_header(&source)
        .expect("parse execute-modules header")
        .expect("graph.program must declare # execute-modules:");
    let program_dir = program.parent().expect("program directory");
    let catalog = resolve_execute_modules_dir(program_dir, &relative)
        .expect("graph.program catalog must resolve inside its directory tree");
    assert_eq!(
        catalog,
        fs::canonicalize(program_dir).expect("canonical program directory")
    );
}

#[test]
fn queue_monitor_example_declares_valid_catalog_header() {
    let program = example_path("examples/modules/queue_monitor/queue_monitor.graph.program");
    let source = fs::read_to_string(&program).expect("read queue_monitor.graph.program");
    let relative = execute_modules_header(&source)
        .expect("parse execute-modules header")
        .expect("queue_monitor.graph.program must declare # execute-modules:");
    let program_dir = program.parent().expect("program directory");
    let catalog = resolve_execute_modules_dir(program_dir, &relative)
        .expect("queue_monitor catalog must resolve inside its directory tree");
    assert_eq!(
        catalog,
        fs::canonicalize(program_dir).expect("canonical program directory")
    );
}

#[test]
fn queue_monitor_example_still_parses_with_catalog_header() {
    let program = example_path("examples/modules/queue_monitor/queue_monitor.graph.program");
    let source = fs::read_to_string(&program).expect("read queue_monitor.graph.program");
    let program_dir = program.parent().expect("program directory");
    let registry = flow::manifest::Registry::load(program_dir).expect("load queue_monitor catalog");
    let plan = flow::graph::parse(&source, &registry).expect("parse queue_monitor graph");
    plan.validate_with_registry(&registry)
        .expect("validate queue_monitor graph");
}

#[cfg(all(feature = "lsp", not(target_arch = "wasm32")))]
mod lsp {
    use super::example_path;
    use flow::language_server::run_with_io;
    use flow::manifest::Registry;
    use serde_json::{json, Value as JsonValue};
    use std::fs;
    use std::path::Path;

    fn request(id: u64, method: &str, params: JsonValue) -> JsonValue {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn frame(message: JsonValue) -> Vec<u8> {
        let body = serde_json::to_vec(&message).expect("encode JSON-RPC message");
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
            let header = std::str::from_utf8(&bytes[..header_end]).expect("utf8 header");
            let length: usize = header
                .strip_prefix("Content-Length: ")
                .expect("content length header")
                .trim()
                .parse()
                .expect("content length integer");
            let body_start = header_end + 4;
            let body = &bytes[body_start..body_start + length];
            messages.push(serde_json::from_slice(body).expect("decode JSON-RPC body"));
            bytes = &bytes[body_start + length..];
        }
        messages
    }

    fn run_session(
        workspace_root: &Path,
        open_docs: &[(&str, &str)],
        requests: Vec<(u64, &str, JsonValue)>,
        registry: Registry,
    ) -> Vec<JsonValue> {
        let root_uri = url::Url::from_file_path(workspace_root)
            .expect("workspace file URI")
            .to_string();
        let mut input = frame(request(
            1,
            "initialize",
            json!({ "workspaceFolders": [{ "uri": root_uri, "name": "workspace" }] }),
        ));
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
        run_with_io(input.as_slice(), &mut output, registry).expect("LSP session");
        decode_frames(&output)
    }

    fn diagnostics_for<'a>(messages: &'a [JsonValue], uri: &str) -> &'a [JsonValue] {
        messages
            .iter()
            .rev()
            .find(|message| {
                message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == uri
            })
            .and_then(|message| message["params"]["diagnostics"].as_array())
            .map(Vec::as_slice)
            .unwrap_or_else(|| panic!("missing publishDiagnostics for {uri}: {messages:#?}"))
    }

    fn response_for<'a>(messages: &'a [JsonValue], id: u64) -> &'a JsonValue {
        messages
            .iter()
            .find(|message| message["id"] == id)
            .unwrap_or_else(|| panic!("missing response for id {id}: {messages:#?}"))
    }

    #[test]
    fn lsp_validates_example_caller_without_manifest_env() {
        let program = example_path("examples/modules/caller.program");
        let source = fs::read_to_string(&program).expect("read caller.program");
        let uri = url::Url::from_file_path(&program)
            .expect("caller URI")
            .to_string();
        let workspace_root = program.parent().expect("examples/modules");
        let messages = run_session(
            workspace_root,
            &[(&uri, &source)],
            Vec::new(),
            Registry::default(),
        );
        let diagnostics = diagnostics_for(&messages, &uri);
        assert!(
            diagnostics.is_empty(),
            "expected caller.program to validate with no manifest env var: {diagnostics:#?}"
        );
    }

    #[test]
    fn lsp_merges_declared_catalog_alongside_base_registry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let catalog = dir.path().join("catalog");
        fs::create_dir_all(&catalog).expect("create catalog");
        fs::write(
            catalog.join("custom.greet.json"),
            json!({
                "name": "custom.greet",
                "binary": "echo",
                "parameters": { "who": { "type": "string", "required": true } },
                "arguments": [{ "parameter": "who" }]
            })
            .to_string(),
        )
        .expect("write custom manifest");

        let program = dir.path().join("caller.program");
        let source =
            "# execute-modules: ./catalog\nrun core.ping\nrun custom.greet with who \"world\"\n";
        fs::write(&program, source).expect("write caller.program");
        let uri = url::Url::from_file_path(&program)
            .expect("program URI")
            .to_string();

        let complete_program = dir.path().join("complete.program");
        let complete_source = "# execute-modules: ./catalog\nrun \n";
        fs::write(&complete_program, complete_source).expect("write complete.program");
        let complete_uri = url::Url::from_file_path(&complete_program)
            .expect("complete program URI")
            .to_string();

        let base_registry = Registry::from_sources(&[json!({
            "name": "core.ping",
            "binary": "echo",
            "parameters": {},
            "arguments": []
        })
        .to_string()])
        .expect("build base registry");

        let messages = run_session(
            dir.path(),
            &[(&uri, source), (&complete_uri, complete_source)],
            vec![(
                2,
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": complete_uri },
                    "position": { "line": 1, "character": 4 }
                }),
            )],
            base_registry,
        );
        let diagnostics = diagnostics_for(&messages, &uri);
        assert!(
            diagnostics.is_empty(),
            "both core and catalog applets must resolve cleanly: {diagnostics:#?}"
        );

        let items = response_for(&messages, 2)["result"]["items"]
            .as_array()
            .expect("completion items");
        assert!(
            items.iter().any(|item| item["label"] == "custom.greet"),
            "completion must include custom.greet: {items:#?}"
        );
        assert!(
            items.iter().any(|item| item["label"] == "core.ping"),
            "completion must preserve core.ping: {items:#?}"
        );
    }

    #[test]
    fn lsp_merges_program_module_catalog_with_shipped_manifests() {
        let program = example_path("examples/modules/caller.program");
        let source = fs::read_to_string(&program).expect("read caller.program");
        let uri = url::Url::from_file_path(&program)
            .expect("caller URI")
            .to_string();
        let workspace_root = program.parent().expect("examples/modules");
        let shipped = Registry::load(&example_path("manifests")).expect("load shipped manifests");
        let messages = run_session(workspace_root, &[(&uri, &source)], Vec::new(), shipped);
        let diagnostics = diagnostics_for(&messages, &uri);
        assert!(
            diagnostics.is_empty(),
            "expected caller.program to validate with shipped manifests merged: {diagnostics:#?}"
        );
    }

    #[test]
    fn lsp_refuses_catalog_shadowing_shipped_applet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let catalog = dir.path().join("catalog");
        fs::create_dir_all(&catalog).expect("create catalog");
        fs::write(
            catalog.join("shadow.json"),
            json!({
                "name": "core.ping",
                "binary": "echo",
                "parameters": {},
                "arguments": []
            })
            .to_string(),
        )
        .expect("write shadow manifest");

        let program = dir.path().join("caller.program");
        let source = "# execute-modules: ./catalog\nrun core.ping\n";
        fs::write(&program, source).expect("write caller.program");
        let uri = url::Url::from_file_path(&program)
            .expect("program URI")
            .to_string();

        let base_registry = Registry::from_sources(&[json!({
            "name": "core.ping",
            "binary": "echo",
            "parameters": {},
            "arguments": []
        })
        .to_string()])
        .expect("build base registry");

        let messages = run_session(dir.path(), &[(&uri, source)], Vec::new(), base_registry);
        let diagnostics = diagnostics_for(&messages, &uri);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["code"] == "execute.modules.header"
                    && diagnostic["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("shadows shipped applet"))
            }),
            "expected shadowing refusal diagnostic: {diagnostics:#?}"
        );
    }

    #[test]
    fn lsp_refuses_catalog_phrase_colliding_with_shipped_applet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let catalog = dir.path().join("catalog");
        fs::create_dir_all(&catalog).expect("create catalog");
        fs::write(
            catalog.join("phrase_shadow.json"),
            json!({
                "name": "custom.other",
                "phrases": ["ping core"],
                "binary": "echo",
                "parameters": {},
                "arguments": []
            })
            .to_string(),
        )
        .expect("write phrase shadow manifest");

        let program = dir.path().join("caller.program");
        let source = "# execute-modules: ./catalog\nrun custom.other\n";
        fs::write(&program, source).expect("write caller.program");
        let uri = url::Url::from_file_path(&program)
            .expect("program URI")
            .to_string();

        let base_registry = Registry::from_sources(&[json!({
            "name": "core.ping",
            "phrases": ["ping core"],
            "binary": "echo",
            "parameters": {},
            "arguments": []
        })
        .to_string()])
        .expect("build base registry");

        let messages = run_session(dir.path(), &[(&uri, source)], Vec::new(), base_registry);
        let diagnostics = diagnostics_for(&messages, &uri);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["code"] == "execute.modules.header"
                    && diagnostic["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("shadows shipped applet"))
            }),
            "expected phrase shadowing refusal diagnostic: {diagnostics:#?}"
        );
    }

    #[test]
    fn lsp_refuses_path_traversal_header_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tree = dir.path().join("tree");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&tree).expect("create tree");
        fs::create_dir_all(&outside).expect("create outside");

        let program = tree.join("caller.program");
        let source = "# execute-modules: ../outside\naccept payload as json\n";
        fs::write(&program, source).expect("write caller.program");
        let uri = url::Url::from_file_path(&program)
            .expect("program URI")
            .to_string();

        let messages = run_session(&tree, &[(&uri, source)], Vec::new(), Registry::default());
        let diagnostics = diagnostics_for(&messages, &uri);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["code"] == "execute.modules.header"
                    && diagnostic["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("must not contain `..`"))
            }),
            "expected traversal refusal diagnostic: {diagnostics:#?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn lsp_refuses_symlink_catalog_escaping_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tree = dir.path().join("tree");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&tree).expect("create tree");
        fs::create_dir_all(&outside).expect("create outside");
        std::os::unix::fs::symlink(&outside, tree.join("catalog")).expect("create symlink");

        let program = tree.join("caller.program");
        let source = "# execute-modules: ./catalog\naccept payload as json\n";
        fs::write(&program, source).expect("write caller.program");
        let uri = url::Url::from_file_path(&program)
            .expect("program URI")
            .to_string();

        let messages = run_session(&tree, &[(&uri, source)], Vec::new(), Registry::default());
        let diagnostics = diagnostics_for(&messages, &uri);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["code"] == "execute.modules.header"
                    && diagnostic["message"].as_str().is_some_and(|message| {
                        message.contains("outside the program's directory tree")
                    })
            }),
            "expected symlink escape refusal diagnostic: {diagnostics:#?}"
        );
    }
}
