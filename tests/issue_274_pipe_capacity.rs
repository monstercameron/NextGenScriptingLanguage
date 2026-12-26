//! Integration tests for issue #274: best-effort native pipe capacity tuning.

#[cfg(unix)]
mod unix_tests {
    use flow::ast::Value;
    use flow::manifest::Registry;
    use flow::{parser, runtime};
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Duration;

    const PIPE_CAPACITY_ENV: &str = "EXECUTE_PIPE_CAPACITY_BYTES";
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        previous: Option<OsString>,
    }

    impl EnvGuard {
        fn set(value: Option<&str>) -> Self {
            let previous = std::env::var_os(PIPE_CAPACITY_ENV);
            match value {
                Some(raw) => std::env::set_var(PIPE_CAPACITY_ENV, raw),
                None => std::env::remove_var(PIPE_CAPACITY_ENV),
            }
            Self { previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(raw) => std::env::set_var(PIPE_CAPACITY_ENV, raw),
                None => std::env::remove_var(PIPE_CAPACITY_ENV),
            }
        }
    }

    fn options(cwd: &Path, max_output_bytes: usize) -> runtime::RunOptions {
        let mut options = runtime::RunOptions::new(cwd.to_path_buf());
        options.max_output_bytes = max_output_bytes;
        options.command_timeout = Some(Duration::from_secs(30));
        options
    }

    fn deterministic_payload(len: usize) -> Vec<u8> {
        const LINE: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ-_\n";
        LINE.iter().copied().cycle().take(len).collect()
    }

    fn record(value: Value) -> BTreeMap<String, Value> {
        let Value::Record(fields) = value else {
            panic!("expected an execution result record");
        };
        fields
    }

    fn cat_pipeline_source(input_path: &Path, stages: usize) -> String {
        assert!(stages >= 1);
        let args = ["-c", "exec cat \"$1\"", "sh", input_path.to_str().unwrap()];
        let mut source = format!(
            "run \"sh\" with arguments {}\n",
            serde_json::to_string(&args).unwrap()
        );
        for _ in 1..stages {
            source.push_str("pipe to \"sh\" with arguments [\"-c\", \"exec cat\"]\n");
        }
        source
    }

    #[test]
    fn multistage_pipeline_1mib_plus_parity_across_pipe_capacities() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let payload = deterministic_payload(1_572_864);
        let input_path = root.path().join("payload.txt");
        fs::write(&input_path, &payload).unwrap();
        let program = parser::parse(&cat_pipeline_source(&input_path, 3)).unwrap();
        let registry = Registry::default();

        for setting in [
            None,
            Some("0"),
            Some("65536"),
            Some("262144"),
            Some("1048576"),
            Some("not-a-number"),
            Some("2147483647"),
            Some("999999999999999999999"),
        ] {
            let _guard = EnvGuard::set(setting);
            let result = runtime::run(&program, &registry, &options(root.path(), payload.len()))
                .unwrap_or_else(|err| {
                    panic!("pipeline failed for {PIPE_CAPACITY_ENV}={setting:?}: {err:#}")
                });
            assert_eq!(
                result.output.len(),
                payload.len(),
                "length mismatch for {PIPE_CAPACITY_ENV}={setting:?}"
            );
            assert_eq!(
                result.output, payload,
                "byte mismatch for {PIPE_CAPACITY_ENV}={setting:?}"
            );
        }
    }

    #[test]
    fn multistage_pipeline_preserves_exit_status_across_pipe_capacities() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let payload = deterministic_payload(512 * 1024);
        let input_path = root.path().join("status_payload.txt");
        fs::write(&input_path, &payload).unwrap();
        let args = ["-c", "exec cat \"$1\"", "sh", input_path.to_str().unwrap()];
        let source = format!(
            "run \"sh\" with arguments {}\n\
             pipe to \"sh\" with arguments [\"-c\", \"cat >/dev/null; exit 17\"]\n\
             pipe to \"sh\" with arguments [\"-c\", \"exec cat\"]\n",
            serde_json::to_string(&args).unwrap()
        );
        let program = parser::parse(&source).unwrap();
        let registry = Registry::default();

        for setting in [None, Some("0"), Some("262144"), Some("invalid")] {
            let _guard = EnvGuard::set(setting);
            let error = runtime::run(&program, &registry, &options(root.path(), payload.len()))
                .err()
                .unwrap_or_else(|| {
                    panic!("expected exit 17 failure for {PIPE_CAPACITY_ENV}={setting:?}")
                });
            let result = record(runtime::execution_result::error_value(&error));
            assert_eq!(result.get("kind"), Some(&Value::String("failure".into())));
            assert_eq!(
                result.get("outcome"),
                Some(&Value::String("exit_17".into()))
            );
            assert_eq!(result.get("status"), Some(&Value::Integer(17)));
            assert_eq!(result.get("stdout_captured"), Some(&Value::Bool(true)));
            let Some(Value::List(stages)) = result.get("stages") else {
                panic!("expected stage records for {PIPE_CAPACITY_ENV}={setting:?}");
            };
            assert_eq!(stages.len(), 3);
        }
    }

    #[test]
    fn tiny_and_empty_pipelines_have_no_regression() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let registry = Registry::default();

        for (index, text) in ["", "x", "two words\n"].iter().enumerate() {
            let input_path = root.path().join(format!("tiny_{index}.txt"));
            fs::write(&input_path, text.as_bytes()).unwrap();
            for stages in [1, 3] {
                let program = parser::parse(&cat_pipeline_source(&input_path, stages)).unwrap();
                for setting in [None, Some("0"), Some("262144"), Some("invalid")] {
                    let _guard = EnvGuard::set(setting);
                    let result = runtime::run(
                        &program,
                        &registry,
                        &options(root.path(), text.len().max(64)),
                    )
                    .unwrap_or_else(|err| {
                        panic!("tiny pipeline (stages={stages}, env={setting:?}) failed: {err:#}")
                    });
                    assert_eq!(result.output, text.as_bytes());
                    if text.is_empty() {
                        assert_eq!(
                            result.output.capacity(),
                            0,
                            "empty captures must not allocate"
                        );
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_pipe_resize_fallback_never_blocks_pipeline_launch() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let payload = deterministic_payload(1_310_720);
        let input_path = root.path().join("fallback_payload.txt");
        fs::write(&input_path, &payload).unwrap();
        let program = parser::parse(&cat_pipeline_source(&input_path, 4)).unwrap();
        let registry = Registry::default();

        for setting in ["1", "-42", "2147483647"] {
            let _guard = EnvGuard::set(Some(setting));
            let result = runtime::run(&program, &registry, &options(root.path(), payload.len()))
                .unwrap_or_else(|err| {
                    panic!("fallback pipeline failed for {PIPE_CAPACITY_ENV}={setting}: {err:#}")
                });
            assert_eq!(result.output, payload);
        }
    }

    #[test]
    fn trace_mode_works_with_tuned_pipe_capacity() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let payload = deterministic_payload(128 * 1024);
        let input_path = root.path().join("trace_payload.txt");
        fs::write(&input_path, &payload).unwrap();
        let program = parser::parse(&cat_pipeline_source(&input_path, 2)).unwrap();
        let mut opts = options(root.path(), payload.len());
        opts.trace = true;
        let _guard = EnvGuard::set(Some("262144"));
        let result = runtime::run(&program, &Registry::default(), &opts).unwrap();
        assert_eq!(result.output, payload);
    }
}
