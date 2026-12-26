#[cfg(unix)]
mod command_env_tests {
    use flow::manifest::Registry;
    use flow::runtime::{run, run_checkpointed, CheckpointOptions, RunOptions};
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn write_executable(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn is_sha256_hex(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }

    fn read_lines(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn checkpointed_command_receives_same_idempotency_key_on_retry_uncertain_and_new_key_on_fresh_run(
    ) {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("work");
        let ckpt_a = temp.path().join("ckpt-a");
        let ckpt_b = temp.path().join("ckpt-b");
        fs::create_dir_all(&cwd).unwrap();

        let keys_log = cwd.join("keys.log");
        let ledger = cwd.join("ledger.log");
        let fail_once = cwd.join("fail-once");
        fs::write(&fail_once, "fail").unwrap();

        let script = format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"${{EXECUTE_IDEMPOTENCY_KEY:-}}\" >> '{}'\nif [ -z \"${{EXECUTE_IDEMPOTENCY_KEY:-}}\" ]; then exit 2; fi\nif ! grep -qxF \"$EXECUTE_IDEMPOTENCY_KEY\" '{}' 2>/dev/null; then\n  printf '%s\\n' \"$EXECUTE_IDEMPOTENCY_KEY\" >> '{}'\nfi\nif [ -f '{}' ]; then\n  rm '{}'\n  exit 1\nfi\nprintf 'ok'\n",
            keys_log.display(),
            ledger.display(),
            ledger.display(),
            fail_once.display(),
            fail_once.display(),
        );
        write_executable(&cwd.join("effect.sh"), &script);

        let program_path = cwd.join("main.program");
        let source = "run \"./effect.sh\"\n";
        fs::write(&program_path, source).unwrap();
        let program = flow::parser::parse(source).unwrap();
        let registry = Registry::default();
        let options = RunOptions::new(cwd.clone());

        let mut cp_a = CheckpointOptions {
            directory: ckpt_a.clone(),
            program_path: program_path.clone(),
            resume: false,
            retry_uncertain: false,
        };
        assert!(run_checkpointed(&program, &registry, &options, &cp_a).is_err());

        cp_a.resume = true;
        cp_a.retry_uncertain = false;
        assert!(
            run_checkpointed(&program, &registry, &options, &cp_a).is_err(),
            "uncertain resume without --retry-uncertain must be refused"
        );

        cp_a.retry_uncertain = true;
        let result = run_checkpointed(&program, &registry, &options, &cp_a).unwrap();
        assert_eq!(result.output, b"ok");

        let keys_a = read_lines(&keys_log);
        assert_eq!(keys_a.len(), 2, "expected initial attempt + one retry");
        assert!(is_sha256_hex(&keys_a[0]), "bad key: {:?}", keys_a[0]);
        assert_eq!(
            keys_a[0], keys_a[1],
            "retry of the same checkpointed node must carry the same key"
        );
        let applied = read_lines(&ledger);
        assert_eq!(
            applied.len(),
            1,
            "deduplicating ledger must record exactly one effect"
        );

        // Fresh run in a new checkpoint directory derives a distinct key.
        let cp_b = CheckpointOptions {
            directory: ckpt_b,
            program_path: program_path.clone(),
            resume: false,
            retry_uncertain: false,
        };
        run_checkpointed(&program, &registry, &options, &cp_b).unwrap();
        let all_keys = read_lines(&keys_log);
        assert_eq!(all_keys.len(), 3);
        assert!(is_sha256_hex(&all_keys[2]));
        assert_ne!(all_keys[2], keys_a[0]);

        // Deleting and recreating the checkpoint directory at the same path
        // also derives a fresh key on Unix (distinct directory inode).
        fs::remove_dir_all(&ckpt_a).unwrap();
        let cp_recreated = CheckpointOptions {
            directory: ckpt_a,
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        run_checkpointed(&program, &registry, &options, &cp_recreated).unwrap();
        let all_keys = read_lines(&keys_log);
        assert_eq!(all_keys.len(), 4);
        assert!(is_sha256_hex(&all_keys[3]));
        assert_ne!(all_keys[3], keys_a[0]);
        assert_ne!(all_keys[3], all_keys[2]);
    }

    #[test]
    fn checkpointed_steps_and_pipeline_stages_receive_distinct_idempotency_keys() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("work");
        let ckpt = temp.path().join("ckpt");
        fs::create_dir_all(&cwd).unwrap();

        let keys_log = cwd.join("keys.log");
        write_executable(
            &cwd.join("rec.sh"),
            &format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' \"${{EXECUTE_IDEMPOTENCY_KEY:-}}\" >> '{}'\nprintf 'ok'\n",
                keys_log.display()
            ),
        );

        let program_path = cwd.join("main.program");
        let source = "run \"./rec.sh\"\nrun \"./rec.sh\"\nrun \"./rec.sh\"\nthen \"./rec.sh\"\n";
        fs::write(&program_path, source).unwrap();
        let program = flow::parser::parse(source).unwrap();
        let registry = Registry::default();
        let options = RunOptions::new(cwd);
        let cp = CheckpointOptions {
            directory: ckpt,
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        run_checkpointed(&program, &registry, &options, &cp).unwrap();

        let keys = read_lines(&keys_log);
        assert_eq!(keys.len(), 4);
        for key in &keys {
            assert!(is_sha256_hex(key), "bad key: {key:?}");
        }
        let unique: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        assert_eq!(
            unique.len(),
            4,
            "distinct steps and pipeline stages must receive distinct keys: {keys:?}"
        );
    }

    #[test]
    fn checkpointed_for_each_loop_keeps_key_across_element_resume_and_separates_iterations() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("work");
        let ckpt = temp.path().join("ckpt");
        fs::create_dir_all(&cwd).unwrap();

        let keys_log = cwd.join("keys.log");
        let fail_beta = cwd.join("fail-beta");
        fs::write(&fail_beta, "fail").unwrap();

        let script = format!(
            "#!/bin/sh\nset -eu\nitem=\"$1\"\nprintf '%s:%s\\n' \"$item\" \"${{EXECUTE_IDEMPOTENCY_KEY:-}}\" >> '{}'\nif [ \"$item\" = \"beta\" ] && [ -f '{}' ]; then\n  rm '{}'\n  exit 1\nfi\nprintf '%s' \"$item\"\n",
            keys_log.display(),
            fail_beta.display(),
            fail_beta.display(),
        );
        write_executable(&cwd.join("elem.sh"), &script);

        let program_path = cwd.join("loop.program");
        let source = "for each item in [\"alpha\", \"beta\", \"gamma\"]\n  run \"./elem.sh\" with arguments [item]\n";
        fs::write(&program_path, source).unwrap();
        let program = flow::parser::parse(source).unwrap();
        let registry = Registry::default();
        let options = RunOptions::new(cwd);

        let mut cp = CheckpointOptions {
            directory: ckpt,
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        assert!(run_checkpointed(&program, &registry, &options, &cp).is_err());

        cp.resume = true;
        cp.retry_uncertain = true;
        run_checkpointed(&program, &registry, &options, &cp).unwrap();

        let entries: Vec<(String, String)> = read_lines(&keys_log)
            .into_iter()
            .map(|line| {
                let (item, key) = line.split_once(':').unwrap();
                assert!(is_sha256_hex(key), "bad key for {item}: {key:?}");
                (item.to_owned(), key.to_owned())
            })
            .collect();
        // alpha ran once (committed and skipped on resume), beta ran twice
        // (failed once, retried on resume), gamma ran once.
        assert_eq!(entries.len(), 4, "entries: {entries:?}");
        assert_eq!(entries[0].0, "alpha");
        assert_eq!(entries[1].0, "beta");
        assert_eq!(entries[2].0, "beta");
        assert_eq!(entries[3].0, "gamma");
        assert_eq!(
            entries[1].1, entries[2].1,
            "resumed beta element must reuse its original idempotency key"
        );
        assert_ne!(entries[0].1, entries[1].1);
        assert_ne!(entries[1].1, entries[3].1);
        assert_ne!(entries[0].1, entries[3].1);
    }

    #[test]
    fn non_checkpointed_run_does_not_receive_or_leak_idempotency_key() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("work");
        let ckpt = temp.path().join("ckpt");
        fs::create_dir_all(&cwd).unwrap();

        write_executable(
            &cwd.join("print_key.sh"),
            "#!/bin/sh\nprintf '%s' \"${EXECUTE_IDEMPOTENCY_KEY:-__UNSET__}\"\n",
        );

        let program_path = cwd.join("main.program");
        let source = "run \"./print_key.sh\"\n";
        fs::write(&program_path, source).unwrap();
        let program = flow::parser::parse(source).unwrap();
        let registry = Registry::default();
        let options = RunOptions::new(cwd);

        let cp = CheckpointOptions {
            directory: ckpt,
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        let checkpointed = run_checkpointed(&program, &registry, &options, &cp).unwrap();
        assert!(is_sha256_hex(
            std::str::from_utf8(&checkpointed.output).unwrap()
        ));

        let plain = run(&program, &registry, &options).unwrap();
        assert_eq!(plain.output, b"__UNSET__");
    }
}

#[cfg(feature = "remote")]
mod remote_tests {
    use flow::contracts::{
        AppletBackend, AppletContract, AppletPort, AppletPorts, EffectCertainty, Lifecycle,
        OutcomeKind, OutcomeSpec, OutputType, PortDelivery, RemoteEndpointConfig, Sensitivity,
        ValueSchema,
    };
    use flow::remote::{
        RemoteAppletDescriptor, RemoteAppletIdentity, RemoteClient, RemoteErrorKind,
        RemoteIdempotencyContract, RemoteRequest, IDEMPOTENCY_KEY_HEADER, MAX_IDEMPOTENCY_KEY_LEN,
        PROTOCOL_VERSION,
    };
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    struct RecordedRequest {
        headers: BTreeMap<String, String>,
        body: Value,
    }

    /// Accept `count` requests, record headers and JSON body, deduplicate
    /// applied effects by `Idempotency-Key`, and echo each request's `request_id`.
    fn recording_server(
        count: usize,
    ) -> (
        String,
        Arc<AtomicUsize>,
        Arc<Mutex<BTreeSet<String>>>,
        mpsc::Receiver<RecordedRequest>,
    ) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(AtomicUsize::new(0));
        let seen_thread = Arc::clone(&seen);
        let ledger = Arc::new(Mutex::new(BTreeSet::new()));
        let ledger_thread = Arc::clone(&ledger);
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for _ in 0..count {
                let (mut stream, _) = listener.accept().unwrap();
                let (headers, body) = read_request(&mut stream);
                seen_thread.fetch_add(1, Ordering::SeqCst);
                if let Some(key) = headers.get(&IDEMPOTENCY_KEY_HEADER.to_ascii_lowercase()) {
                    ledger_thread.lock().unwrap().insert(key.clone());
                }
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                let request_id = parsed["request_id"].as_str().unwrap().to_owned();
                let _ = sender.send(RecordedRequest {
                    headers,
                    body: parsed,
                });
                let reply = serde_json::to_vec(&json!({
                    "protocol_version": 1,
                    "request_id": request_id,
                    "status": 0,
                    "outputs": {},
                    "error": Value::Null,
                }))
                .unwrap();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.execute.applet+json;version=1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&reply);
                let _ = stream.flush();
            }
        });
        (format!("http://{address}"), seen, ledger, receiver)
    }

    fn read_request(stream: &mut TcpStream) -> (BTreeMap<String, String>, Vec<u8>) {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut headers = BTreeMap::new();
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header == "\r\n" || header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.trim_end().split_once(':') {
                let lower = name.trim().to_ascii_lowercase();
                let trimmed = value.trim().to_owned();
                if lower == "content-length" {
                    length = trimmed.parse().unwrap();
                }
                headers.insert(lower, trimmed);
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        (headers, body)
    }

    fn remote_config(url: String) -> RemoteEndpointConfig {
        let mut config = RemoteEndpointConfig::new(url);
        config.allow_loopback_http_fixture = true;
        config
    }

    fn schema() -> ValueSchema {
        ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Text,
            nullable: false,
            enum_values: None,
            single_line: false,
            minimum: None,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            pattern: None,
        }
    }

    fn port() -> AppletPort {
        AppletPort {
            schema: schema(),
            delivery: PortDelivery::Single,
            sensitivity: Sensitivity::Unknown,
            pointer: None,
            encoding: None,
        }
    }

    fn contract() -> AppletContract {
        AppletContract {
            version: 1,
            backend: AppletBackend::InProcess,
            lifecycle: Lifecycle::OneShot,
            program: None,
            remote: None,
            environment: None,
            output: None,
            outcomes: vec![OutcomeSpec {
                status: 0,
                name: "success".into(),
                kind: OutcomeKind::Success,
                effect_certainty: Some(EffectCertainty::KnownResponse),
            }],
            capabilities: Vec::new(),
            effects: Vec::new(),
            result_envelope: false,
            deprecated: false,
            replaced_by: None,
            reversibility: Default::default(),
            reconciler: None,
            health: Vec::new(),
            recovery: None,
            ports: Some(AppletPorts {
                inputs: BTreeMap::from([("name".into(), port())]),
                outputs: BTreeMap::from([("result".into(), port())]),
                events: BTreeMap::new(),
            }),
        }
    }

    fn descriptor() -> RemoteAppletDescriptor {
        RemoteAppletDescriptor {
            protocol_version: PROTOCOL_VERSION,
            identity: RemoteAppletIdentity {
                name: "demo.ledger".into(),
                version: "1.0.0".into(),
            },
            contract: contract(),
            events: Vec::new(),
            idempotency: Some(RemoteIdempotencyContract {
                scope: "account:demo/operation:apply".into(),
                operations: BTreeSet::from(["apply".into()]),
                minimum_retention_seconds: 60,
            }),
        }
    }

    fn cached_client(url: String, descriptor: RemoteAppletDescriptor) -> RemoteClient {
        let client = RemoteClient::new(remote_config(url)).unwrap();
        client.use_cached_descriptor(descriptor).unwrap();
        client
    }

    #[test]
    fn retried_request_for_the_same_node_carries_the_same_key_in_header_and_body() {
        let desc = descriptor();
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        // One logical request, sent twice: the second send models a retry after an
        // uncertain first send. Both body and HTTP Idempotency-Key header carry it.
        let request = RemoteRequest::new("apply")
            .with_idempotency_key(key)
            .unwrap();
        let (url, seen, ledger, requests) = recording_server(2);
        let client = cached_client(url, desc.clone());
        client.invoke(&desc, &request).unwrap();
        client.invoke(&desc, &request).unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        let first = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.body["idempotency_key"], json!(key));
        assert_eq!(second.body["idempotency_key"], json!(key));
        assert_eq!(
            first
                .headers
                .get(&IDEMPOTENCY_KEY_HEADER.to_ascii_lowercase())
                .map(String::as_str),
            Some(key)
        );
        assert_eq!(
            second
                .headers
                .get(&IDEMPOTENCY_KEY_HEADER.to_ascii_lowercase())
                .map(String::as_str),
            Some(key)
        );
        assert_eq!(
            ledger.lock().unwrap().len(),
            1,
            "server deduplicating by Idempotency-Key header must record one effect"
        );
    }

    #[test]
    fn supplied_key_is_sent_in_header_and_an_absent_key_sends_neither() {
        let desc = descriptor();
        let max_key = "k".repeat(MAX_IDEMPOTENCY_KEY_LEN);
        let (url, seen, _, requests) = recording_server(1);
        let client = cached_client(url, desc.clone());
        let fresh = RemoteRequest::new("apply")
            .with_idempotency_key(max_key.as_str())
            .unwrap();
        client.invoke(&desc, &fresh).unwrap();
        let req = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(req.body["idempotency_key"], json!(max_key));
        assert_eq!(
            req.headers
                .get(&IDEMPOTENCY_KEY_HEADER.to_ascii_lowercase())
                .map(String::as_str),
            Some(max_key.as_str())
        );
        assert_eq!(seen.load(Ordering::SeqCst), 1);

        // A request without a supplied key carries neither body field nor header.
        let (url, _, _, requests) = recording_server(1);
        let client = cached_client(url, desc.clone());
        client.invoke(&desc, &RemoteRequest::new("apply")).unwrap();
        let req = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(req.body.get("idempotency_key").is_none());
        assert!(!req
            .headers
            .contains_key(&IDEMPOTENCY_KEY_HEADER.to_ascii_lowercase()));
    }

    #[test]
    fn invalid_key_is_rejected_at_construction_and_cannot_inject_headers() {
        for bad in [
            "has a space and secret: hunter2",
            "ok\r\nX-Injected: yes",
            "ok\nX-Injected: yes",
            "ok\0bad",
            "",
        ] {
            let error = RemoteRequest::new("apply")
                .with_idempotency_key(bad)
                .unwrap_err();
            assert_eq!(error.kind, RemoteErrorKind::InvalidRequest, "for {bad:?}");
        }
        let error = RemoteRequest::new("apply")
            .with_idempotency_key("k".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1))
            .unwrap_err();
        assert_eq!(error.kind, RemoteErrorKind::InvalidRequest);

        // Direct field mutation cannot smuggle CRLF into an HTTP header either.
        let desc = descriptor();
        let (url, seen, _, _) = recording_server(0);
        let client = cached_client(url, desc.clone());
        let mut tampered = RemoteRequest::new("apply");
        tampered.idempotency_key = Some("bad\r\nX-Evil: 1".into());
        let error = client.invoke(&desc, &tampered).unwrap_err();
        assert_eq!(error.kind, RemoteErrorKind::InvalidRequest);
        assert_eq!(seen.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn key_for_an_undeclared_operation_is_refused_without_a_request() {
        let desc = descriptor();
        let (url, seen, _, _) = recording_server(0);
        let client = cached_client(url, desc.clone());
        let request = RemoteRequest::new("read")
            .with_idempotency_key("0123456789abcdef")
            .unwrap();
        let error = client.invoke(&desc, &request).unwrap_err();
        assert_eq!(error.kind, RemoteErrorKind::IdempotencyNotDeclared);
        assert_eq!(seen.load(Ordering::SeqCst), 0);
    }
}
