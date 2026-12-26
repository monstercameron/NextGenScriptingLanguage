//! A checkpointed node whose held outputs would pass the 16 MiB record limit fails with
//! the bounded checkpoint diagnostic while it runs, before its completion is recorded
//! (#790). The node is one records-delivery applet that emits 17 outputs of 1 MiB each.
#![cfg(feature = "graph")]

use flow::graph::{self, GraphCheckpointStore, GraphPlan, MemoryGraphStore};
use flow::manifest::Registry;
use flow::runtime::RunOptions;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

const CHUNK_BYTES: usize = 1024 * 1024;
const CHUNKS: usize = 17;

/// Writes the manifests and the 17 MiB JSON list the producer prints. The producer
/// prints the file, so its applet output is one JSON array of 1 MiB strings.
fn write_manifests(root: &Path) -> std::path::PathBuf {
    let manifests = root.join("manifests");
    fs::create_dir(&manifests).unwrap();
    let list = root.join("chunks.json");
    let chunks: Vec<String> = (0..CHUNKS).map(|_| "a".repeat(CHUNK_BYTES)).collect();
    fs::write(&list, serde_json::to_vec(&chunks).unwrap()).unwrap();
    let (binary, produce_args, echo_binary, echo_args) = if cfg!(windows) {
        (
            "cmd.exe",
            json!([
                {"literal": "/d"},
                {"literal": "/c"},
                {"literal": "type"},
                {"literal": list.to_string_lossy()}
            ]),
            "cmd.exe",
            json!([
                {"literal": "/d"},
                {"literal": "/c"},
                {"literal": "echo"},
                {"parameter": "text"}
            ]),
        )
    } else {
        (
            "/bin/cat",
            json!([{"literal": list.to_string_lossy()}]),
            "/bin/echo",
            json!([{"parameter": "text"}]),
        )
    };
    let producer = json!({
        "name": "ctrl.chunks",
        "binary": binary,
        "accepts_stdin": false,
        "cacheable": false,
        "arguments": produce_args,
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": {"kind": "oneshot"},
            "output": {"type": "list", "encoding": "json", "items": {"type": "text"}},
            "outcomes": [{"status": 0, "name": "success", "kind": "success"}],
            "capabilities": [],
            "effects": [],
            "ports": {
                "inputs": {},
                "outputs": {"value": {"schema": {"type": "text"}, "delivery": "records"}}
            }
        }
    });
    let consumer = json!({
        "name": "ctrl.echo",
        "binary": echo_binary,
        "accepts_stdin": false,
        "cacheable": false,
        "parameters": {"text": {"type": "string", "required": true}},
        "arguments": echo_args,
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": {"kind": "oneshot"},
            "output": {"type": "text", "encoding": "raw", "trim_final_lf": true},
            "outcomes": [{"status": 0, "name": "success", "kind": "success"}],
            "capabilities": [],
            "effects": [],
            "ports": {
                "inputs": {"text": {"schema": {"type": "text"}, "delivery": "records"}},
                "outputs": {"value": {"schema": {"type": "text"}, "delivery": "records"}}
            }
        }
    });
    fs::write(manifests.join("ctrl.chunks.json"), producer.to_string()).unwrap();
    fs::write(manifests.join("ctrl.echo.json"), consumer.to_string()).unwrap();
    manifests
}

#[test]
fn held_records_fail_at_the_checkpoint_record_limit_before_completion() {
    let directory = tempfile::tempdir().unwrap();
    let manifests = write_manifests(directory.path());
    let registry = Registry::load(&manifests).unwrap();
    let source = "graph oversized\n\
        \x20 run ctrl.chunks as producer\n\
        \x20 run ctrl.echo as sink\n\
        \x20 bind producer.value to sink.text with capacity 1 lossless\n\
        end graph\n";
    let plan: GraphPlan = graph::parse(source, &registry).unwrap();
    let store = Arc::new(MemoryGraphStore::default());
    let options = RunOptions {
        // The producer's whole output is 17 MiB, so the applet output cap must allow it.
        max_output_bytes: 64 * 1024 * 1024,
        command_timeout: Some(Duration::from_secs(60)),
        ..RunOptions::new(directory.path().to_path_buf())
    };
    let outcome = graph::run_checkpointed(
        plan,
        &registry,
        &options,
        Arc::new(AtomicBool::new(false)),
        store.clone(),
        false,
    );
    let message = match outcome {
        Err(error) => format!("{error:#}"),
        Ok(result) => panic!(
            "a node holding more than the record limit must not complete: {} terminal outputs",
            result.outputs.len()
        ),
    };
    assert!(
        message.contains("16 MiB checkpoint record limit"),
        "{message}"
    );
    let state = store.load().unwrap();
    assert!(
        state.completed.is_empty(),
        "no completion record may be written for the oversized node"
    );
}

#[cfg(unix)]
mod fanin_and_ordering_tests {
    use super::*;
    use flow::ast::Value;
    use flow::graph::{CompletedNode, GraphCheckpointState, PortValue};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    const FANIN_CHUNK_BYTES: usize = 6 * 1024 * 1024;

    struct FailingCompleteStore {
        inner: MemoryGraphStore,
        fail_node: Mutex<Option<String>>,
    }

    impl FailingCompleteStore {
        fn new(fail_node: Option<&str>) -> Self {
            Self {
                inner: MemoryGraphStore::default(),
                fail_node: Mutex::new(fail_node.map(str::to_owned)),
            }
        }

        fn set_fail_node(&self, fail_node: Option<&str>) {
            *self
                .fail_node
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = fail_node.map(str::to_owned);
        }
    }

    impl GraphCheckpointStore for FailingCompleteStore {
        fn load(&self) -> anyhow::Result<GraphCheckpointState> {
            self.inner.load()
        }

        fn begin(&self, node: &str, fingerprint: &str, retry_safe: bool) -> anyhow::Result<()> {
            self.inner.begin(node, fingerprint, retry_safe)
        }

        fn complete(&self, record: CompletedNode) -> anyhow::Result<()> {
            let blocked = self
                .fail_node
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_deref()
                == Some(record.node.as_str());
            if blocked {
                anyhow::bail!("simulated commit failure for {}", record.node);
            }
            self.inner.complete(record)
        }
    }

    fn write_executable(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn completed_names(store: &dyn GraphCheckpointStore) -> Vec<String> {
        let mut names: Vec<String> = store
            .load()
            .unwrap()
            .completed
            .into_iter()
            .map(|record| record.node)
            .collect();
        names.sort();
        names
    }

    fn interrupted_names(store: &dyn GraphCheckpointStore) -> Vec<String> {
        let mut names: Vec<String> = store
            .load()
            .unwrap()
            .interrupted
            .into_iter()
            .map(|record| record.node)
            .collect();
        names.sort();
        names
    }

    fn log_lines(path: &Path) -> Vec<String> {
        if !path.exists() {
            return Vec::new();
        }
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn sink_outputs(result: &graph::GraphRunResult, node_name: &str) -> Vec<String> {
        result
            .outputs
            .iter()
            .filter(|event| event.port.node == node_name && event.port.port == "value")
            .map(|event| match &event.payload {
                PortValue::Value(Value::String(text)) => text.clone(),
                other => panic!("unexpected terminal payload: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn fan_in_node_exceeding_record_limit_fails_without_delivering_and_resumes_after_fix() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let manifests = root.join("manifests");
        fs::create_dir(&manifests).unwrap();

        let producer_log = root.join("producer_runs.log");
        let sink_log = root.join("sink_runs.log");
        let mode_file = root.join("fanin.mode");
        fs::write(&mode_file, "full").unwrap();

        for (name, byte) in [("one", b'a'), ("two", b'b'), ("three", b'c')] {
            let payload_path = root.join(format!("payload_{name}.txt"));
            fs::write(&payload_path, vec![byte; FANIN_CHUNK_BYTES]).unwrap();
        }

        let source_script = root.join("source.sh");
        write_executable(
            &source_script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{log}'\nexec /bin/cat '{root}/payload_'\"$1\"'.txt'\n",
                log = producer_log.display(),
                root = root.display()
            ),
        );
        let fanin_script = root.join("fanin.sh");
        write_executable(
            &fanin_script,
            &format!(
                "#!/bin/sh\nmode=$(cat '{mode}')\nif [ \"$mode\" = \"full\" ]; then\n  exec /bin/cat\nfi\nprintf 'ok:%d\\n' \"$(wc -c | tr -d ' \\n')\"\n",
                mode = mode_file.display()
            ),
        );
        let sink_script = root.join("sink.sh");
        write_executable(
            &sink_script,
            &format!(
                "#!/bin/sh\necho run >> '{log}'\nexec /bin/cat\n",
                log = sink_log.display()
            ),
        );

        let source_manifest = json!({
            "name": "ctrl.source",
            "binary": "/bin/sh",
            "accepts_stdin": false,
            "cacheable": false,
            "parameters": {"name": {"type": "string", "required": true}},
            "arguments": [{"literal": source_script.to_string_lossy()}, {"parameter": "name"}],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": {"kind": "oneshot"},
                "output": {"type": "text", "encoding": "raw", "trim_final_lf": true},
                "outcomes": [{"status": 0, "name": "success", "kind": "success"}],
                "capabilities": [],
                "effects": [],
                "ports": {
                    "inputs": {"name": {"schema": {"type": "text"}, "delivery": "single"}},
                    "outputs": {"value": {"schema": {"type": "text"}, "delivery": "records"}}
                }
            }
        });
        let fanin_manifest = json!({
            "name": "ctrl.fanin",
            "binary": "/bin/sh",
            "accepts_stdin": true,
            "cacheable": false,
            "arguments": [{"literal": fanin_script.to_string_lossy()}],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": {"kind": "oneshot"},
                "output": {"type": "text", "encoding": "raw", "trim_final_lf": true},
                "outcomes": [{"status": 0, "name": "success", "kind": "success"}],
                "capabilities": [],
                "effects": [],
                "ports": {
                    "inputs": {"stdin": {"schema": {"type": "text"}, "delivery": "records", "encoding": "raw"}},
                    "outputs": {"value": {"schema": {"type": "text"}, "delivery": "records"}}
                }
            }
        });
        let sink_manifest = json!({
            "name": "ctrl.sink",
            "binary": "/bin/sh",
            "accepts_stdin": true,
            "cacheable": false,
            "arguments": [{"literal": sink_script.to_string_lossy()}],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": {"kind": "oneshot"},
                "output": {"type": "text", "encoding": "raw", "trim_final_lf": true},
                "outcomes": [{"status": 0, "name": "success", "kind": "success"}],
                "capabilities": [],
                "effects": [],
                "ports": {
                    "inputs": {"stdin": {"schema": {"type": "text"}, "delivery": "records", "encoding": "raw"}},
                    "outputs": {"value": {"schema": {"type": "text"}, "delivery": "records"}}
                }
            }
        });
        fs::write(
            manifests.join("ctrl.source.json"),
            source_manifest.to_string(),
        )
        .unwrap();
        fs::write(
            manifests.join("ctrl.fanin.json"),
            fanin_manifest.to_string(),
        )
        .unwrap();
        fs::write(manifests.join("ctrl.sink.json"), sink_manifest.to_string()).unwrap();

        let registry = Registry::load(&manifests).unwrap();
        let source = "graph fanin_budget\n\
            \x20 run ctrl.source with name \"one\" as one\n\
            \x20 run ctrl.source with name \"two\" as two\n\
            \x20 run ctrl.source with name \"three\" as three\n\
            \x20 run ctrl.fanin as fanin\n\
            \x20 run ctrl.sink as sink\n\
            \x20 bind one.value to fanin.stdin with capacity 1 lossless\n\
            \x20 bind two.value to fanin.stdin with capacity 1 lossless\n\
            \x20 bind three.value to fanin.stdin with capacity 1 lossless\n\
            \x20 bind fanin.value to sink.stdin with capacity 1 lossless\n\
            end graph\n";
        let options = RunOptions {
            max_output_bytes: 16 * 1024 * 1024,
            command_timeout: Some(Duration::from_secs(60)),
            ..RunOptions::new(root.to_path_buf())
        };
        let store = Arc::new(MemoryGraphStore::default());

        // Run 1: each upstream producer commits a 6 MiB output (under the 16 MiB
        // record limit), then `fanin` accumulates 18 MiB across the three fan-in
        // edges and fails before completing or delivering anything downstream.
        let plan: GraphPlan = graph::parse(source, &registry).unwrap();
        let first_error = graph::run_checkpointed(
            plan,
            &registry,
            &options,
            Arc::new(AtomicBool::new(false)),
            store.clone(),
            false,
        )
        .expect_err("fan-in node exceeding 16 MiB must fail");
        let first_message = format!("{first_error:#}");
        assert!(
            first_message.contains("16 MiB checkpoint record limit"),
            "{first_message}"
        );
        assert_eq!(completed_names(store.as_ref()), ["one", "three", "two"]);
        assert_eq!(interrupted_names(store.as_ref()), ["fanin"]);
        assert!(
            log_lines(&sink_log).is_empty(),
            "failed oversized fan-in node must not deliver to sink"
        );
        let initial_producers = log_lines(&producer_log);
        assert_eq!(initial_producers.len(), 3);

        // Run 2: resuming without `retry_uncertain` refuses the interrupted node.
        let plan: GraphPlan = graph::parse(source, &registry).unwrap();
        let refused = graph::run_checkpointed(
            plan,
            &registry,
            &options,
            Arc::new(AtomicBool::new(false)),
            store.clone(),
            false,
        )
        .expect_err("resume without retry_uncertain must refuse interrupted fanin");
        let refused_message = format!("{refused:#}");
        assert!(refused_message.contains("interrupted"), "{refused_message}");
        assert!(refused_message.contains("fanin"), "{refused_message}");
        assert!(log_lines(&sink_log).is_empty());

        // Run 3: fix `fanin` to emit compact records and resume. Upstream producers
        // must replay from checkpoint without re-running; `fanin` commits and delivers
        // all three records to `sink`.
        fs::write(&mode_file, "compact").unwrap();
        let plan: GraphPlan = graph::parse(source, &registry).unwrap();
        let resumed = graph::run_checkpointed(
            plan,
            &registry,
            &options,
            Arc::new(AtomicBool::new(false)),
            store.clone(),
            true,
        )
        .expect("resume after shrinking fan-in output must succeed");

        let expected = format!("ok:{FANIN_CHUNK_BYTES}");
        assert_eq!(
            sink_outputs(&resumed, "sink"),
            vec![expected.clone(), expected.clone(), expected]
        );
        assert_eq!(
            log_lines(&producer_log).len(),
            3,
            "completed upstream producers must replay without re-executing"
        );
        assert_eq!(log_lines(&sink_log).len(), 3);
        assert_eq!(
            completed_names(store.as_ref()),
            ["fanin", "one", "sink", "three", "two"]
        );
        assert!(interrupted_names(store.as_ref()).is_empty());
    }

    #[test]
    fn failed_commit_does_not_deliver_downstream_and_resumes_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let manifests = root.join("manifests");
        fs::create_dir(&manifests).unwrap();

        let one_log = root.join("one_runs.log");
        let sink_log = root.join("sink_runs.log");

        let one_script = root.join("one.sh");
        write_executable(
            &one_script,
            &format!(
                "#!/bin/sh\necho run >> '{log}'\nprintf 'hello\\n'\n",
                log = one_log.display()
            ),
        );
        let mid_script = root.join("mid.sh");
        write_executable(&mid_script, "#!/bin/sh\nexec /bin/cat\n");
        let sink_script = root.join("sink.sh");
        write_executable(
            &sink_script,
            &format!(
                "#!/bin/sh\necho run >> '{log}'\nexec /bin/cat\n",
                log = sink_log.display()
            ),
        );

        let one_manifest = json!({
            "name": "ctrl.one",
            "binary": "/bin/sh",
            "accepts_stdin": false,
            "cacheable": false,
            "arguments": [{"literal": one_script.to_string_lossy()}],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": {"kind": "oneshot"},
                "output": {"type": "text", "encoding": "raw", "trim_final_lf": true},
                "outcomes": [{"status": 0, "name": "success", "kind": "success"}],
                "capabilities": [],
                "effects": [],
                "ports": {
                    "inputs": {},
                    "outputs": {"value": {"schema": {"type": "text"}, "delivery": "records"}}
                }
            }
        });
        let pass_manifest = |name: &str, script: &Path| {
            json!({
                "name": name,
                "binary": "/bin/sh",
                "accepts_stdin": true,
                "cacheable": false,
                "arguments": [{"literal": script.to_string_lossy()}],
                "contract": {
                    "version": 1,
                    "backend": "command",
                    "lifecycle": {"kind": "oneshot"},
                    "output": {"type": "text", "encoding": "raw", "trim_final_lf": true},
                    "outcomes": [{"status": 0, "name": "success", "kind": "success"}],
                    "capabilities": [],
                    "effects": [],
                    "ports": {
                        "inputs": {"stdin": {"schema": {"type": "text"}, "delivery": "records", "encoding": "raw"}},
                        "outputs": {"value": {"schema": {"type": "text"}, "delivery": "records"}}
                    }
                }
            })
        };
        fs::write(manifests.join("ctrl.one.json"), one_manifest.to_string()).unwrap();
        fs::write(
            manifests.join("ctrl.mid.json"),
            pass_manifest("ctrl.mid", &mid_script).to_string(),
        )
        .unwrap();
        fs::write(
            manifests.join("ctrl.sink.json"),
            pass_manifest("ctrl.sink", &sink_script).to_string(),
        )
        .unwrap();

        let registry = Registry::load(&manifests).unwrap();
        let source = "graph durable_before_delivery\n\
            \x20 run ctrl.one as one\n\
            \x20 run ctrl.mid as mid\n\
            \x20 run ctrl.sink as sink\n\
            \x20 bind one.value to mid.stdin with capacity 1 lossless\n\
            \x20 bind mid.value to sink.stdin with capacity 1 lossless\n\
            end graph\n";
        let options = RunOptions {
            command_timeout: Some(Duration::from_secs(30)),
            ..RunOptions::new(root.to_path_buf())
        };
        let store = Arc::new(FailingCompleteStore::new(Some("mid")));

        let plan: GraphPlan = graph::parse(source, &registry).unwrap();
        let error = graph::run_checkpointed(
            plan,
            &registry,
            &options,
            Arc::new(AtomicBool::new(false)),
            store.clone(),
            false,
        )
        .expect_err("failed complete() for mid must fail the run");
        let message = format!("{error:#}");
        assert!(
            message.contains("simulated commit failure for mid"),
            "{message}"
        );
        assert_eq!(completed_names(store.as_ref()), ["one"]);
        assert_eq!(interrupted_names(store.as_ref()), ["mid"]);
        assert!(
            log_lines(&sink_log).is_empty(),
            "sink must not run when mid's completion record fails to commit"
        );
        assert_eq!(log_lines(&one_log).len(), 1);

        store.set_fail_node(None);
        let plan: GraphPlan = graph::parse(source, &registry).unwrap();
        let resumed = graph::run_checkpointed(
            plan,
            &registry,
            &options,
            Arc::new(AtomicBool::new(false)),
            store.clone(),
            true,
        )
        .expect("resume after commit succeeds must deliver downstream");
        assert_eq!(sink_outputs(&resumed, "sink"), vec!["hello".to_owned()]);
        assert_eq!(
            log_lines(&one_log).len(),
            1,
            "completed node `one` must replay without re-executing"
        );
        assert_eq!(log_lines(&sink_log).len(), 1);
        assert_eq!(completed_names(store.as_ref()), ["mid", "one", "sink"]);
        assert!(interrupted_names(store.as_ref()).is_empty());
    }
}
