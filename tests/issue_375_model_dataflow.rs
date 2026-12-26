//! Issue #375: model data-flow policy, `local` loopback sink class, persistence
//! checks (`checkpoint` / `cache`), fixture exemption, and LLM manifest contracts.

use flow::ast::Value;
use flow::capabilities::{
    authorize_cache_persistence, authorize_checkpoint_persistence, authorize_model_endpoint_params,
    authorize_model_sink, classify_model_sink, is_loopback_origin,
    parse_local_sink_from_policy_json, set_local_sink_policy, set_run_model_fixture_dir,
    AppletGrant, CapabilityPolicy, FilesystemGrant, LocalSinkGrant, ModelSinkClass,
};
use flow::contracts::Sensitivity;
use flow::manifest::Registry;
use flow::security::{DataFlowPolicy, PolicyError, SensitivitySet};
use std::collections::{BTreeMap, BTreeSet};

fn model_registry() -> Registry {
    Registry::from_sources(&[
        include_str!("../manifests/jev.classify.json"),
        include_str!("../manifests/llm.ask.json"),
        include_str!("../manifests/llm.extract.json"),
    ])
    .expect("bundled model manifests load cleanly")
}

fn data_flow_policy(json: &str) -> DataFlowPolicy {
    DataFlowPolicy::from_json(json.as_bytes()).expect("valid data-flow policy")
}

fn install_capability_policy(registry: &Registry, applet: &str, origins: &[&str]) {
    let grant = AppletGrant {
        capabilities: BTreeSet::from([
            "process.exec".to_owned(),
            "filesystem.read".to_owned(),
            "network.connect".to_owned(),
        ]),
        binary_sha256: None,
        environment: BTreeSet::new(),
        filesystem: FilesystemGrant::default(),
        network: true,
        network_origins: origins.iter().map(|origin| (*origin).to_owned()).collect(),
        sandbox_required: false,
        resource_limits: None,
    };
    registry.set_host_state(Some(CapabilityPolicy {
        version: 1,
        applets: BTreeMap::from([(applet.to_owned(), grant)]),
        host: None,
        host_environment: BTreeSet::new(),
        deny_privileged: false,
        allow_wrappers: BTreeSet::new(),
    }));
}

#[test]
fn local_sink_class_matches_loopback_origins_only() {
    for endpoint in [
        "http://127.0.0.1:8080/v1",
        "https://127.0.0.1:8443/v1",
        "http://127.0.0.2:11434/v1/chat/completions",
        "http://[::1]:8080/v1",
        "https://[::1]/v1",
        "http://localhost:11434/v1",
        "http://LOCALHOST./v1",
    ] {
        assert!(is_loopback_origin(endpoint), "{endpoint}");
        assert_eq!(
            classify_model_sink(endpoint, false),
            ModelSinkClass::Local,
            "{endpoint}"
        );
        assert_eq!(
            classify_model_sink(endpoint, true),
            ModelSinkClass::Fixture,
            "{endpoint} (fixture)"
        );
    }

    for endpoint in [
        "https://api.typesafe.ai/v1/systemone",
        "https://api.openai.com/v1/responses",
        "http://localhost.evil.test:8080/v1",
        "http://10.0.0.1:8080/v1",
        "http://169.254.169.254/latest/meta-data",
        "http://192.168.1.10:8080/v1",
        "http://0.0.0.0:8080/v1",
        "http://127.0.0.1@evil.test/v1",
        "http://127.0.0.1:8080/v1#frag",
    ] {
        assert!(!is_loopback_origin(endpoint), "{endpoint}");
        assert_eq!(
            classify_model_sink(endpoint, false),
            ModelSinkClass::Remote,
            "{endpoint}"
        );
    }
}

#[test]
fn local_sink_allows_confidential_to_loopback_and_denies_remote() {
    let registry = model_registry();
    registry.set_host_state(data_flow_policy(
        r#"{"version":1,"remote_sinks":{"https://api.typesafe.ai":{"allow":["public"]},"https://api.openai.com":{"allow":["public"]}}}"#,
    ));
    set_local_sink_policy(
        &registry,
        Some(LocalSinkGrant::new([
            Sensitivity::Public,
            Sensitivity::Internal,
            Sensitivity::Confidential,
        ])),
    );

    let confidential = SensitivitySet::from_label(Sensitivity::Confidential);
    let unknown = SensitivitySet::from_label(Sensitivity::Unknown);
    let public = SensitivitySet::from_label(Sensitivity::Public);

    // Loopback endpoints permit confidential data under the `local` grant.
    for endpoint in [
        "http://127.0.0.1:11434/v1/chat/completions",
        "http://[::1]:11434/v1/chat/completions",
        "http://localhost:11434/v1/chat/completions",
    ] {
        let decision =
            authorize_model_sink(&registry, "llm.ask", endpoint, false, &confidential).unwrap();
        assert_eq!(decision.sink_class, ModelSinkClass::Local);
        assert_eq!(decision.labels, vec!["confidential"]);
        assert!(decision.allowed);

        // Unknown is not in `local.allow`, so it is still refused.
        let denied =
            authorize_model_sink(&registry, "llm.ask", endpoint, false, &unknown).unwrap_err();
        assert_eq!(
            denied.downcast_ref::<PolicyError>(),
            Some(&PolicyError::DataFlowDenied)
        );
    }

    // Remote provider endpoints never inherit `local.allow`.
    for endpoint in [
        "https://api.typesafe.ai/v1/systemone",
        "https://api.openai.com/v1/responses",
    ] {
        let denied =
            authorize_model_sink(&registry, "llm.ask", endpoint, false, &confidential).unwrap_err();
        assert_eq!(
            denied.downcast_ref::<PolicyError>(),
            Some(&PolicyError::DataFlowDenied)
        );
        let ok = authorize_model_sink(&registry, "llm.ask", endpoint, false, &public).unwrap();
        assert_eq!(ok.sink_class, ModelSinkClass::Remote);
        assert!(ok.allowed);
    }
}

#[test]
fn local_sink_policy_alone_denies_remote_fail_closed() {
    let registry = model_registry();
    set_local_sink_policy(
        &registry,
        Some(LocalSinkGrant::new([
            Sensitivity::Public,
            Sensitivity::Internal,
            Sensitivity::Confidential,
        ])),
    );
    let confidential = SensitivitySet::from_label(Sensitivity::Confidential);
    let public = SensitivitySet::from_label(Sensitivity::Public);

    // Loopback allowed with capability policy listing the loopback origin.
    install_capability_policy(&registry, "llm.ask", &["http://127.0.0.1:8080"]);
    let manifest = registry.resolve("llm.ask").unwrap().clone();
    let params = BTreeMap::from([
        ("model".to_owned(), Value::String("local-model".to_owned())),
        (
            "instruction".to_owned(),
            Value::String("summarize".to_owned()),
        ),
        (
            "endpoint".to_owned(),
            Value::String("http://127.0.0.1:8080/v1".to_owned()),
        ),
    ]);
    let granted = authorize_model_endpoint_params(
        &registry,
        &manifest,
        &params,
        &BTreeMap::new(),
        &confidential,
    )
    .unwrap();
    assert_eq!(granted.as_deref(), Some("http://127.0.0.1:8080"));

    // Remote default endpoint fails closed when only `local` is granted.
    let default_params = BTreeMap::from([
        ("model".to_owned(), Value::String("gpt-5".to_owned())),
        (
            "instruction".to_owned(),
            Value::String("summarize".to_owned()),
        ),
    ]);
    let denied = authorize_model_endpoint_params(
        &registry,
        &manifest,
        &default_params,
        &BTreeMap::new(),
        &public,
    )
    .unwrap_err();
    assert_eq!(
        denied.downcast_ref::<PolicyError>(),
        Some(&PolicyError::DataFlowDenied)
    );
}

#[test]
fn secret_to_remote_and_unlisted_local_are_refused() {
    let registry = model_registry();
    registry.set_host_state(data_flow_policy(
        r#"{"version":1,"remote_sinks":{"https://api.openai.com":{"allow":["public","internal","confidential"]}}}"#,
    ));
    set_local_sink_policy(
        &registry,
        Some(LocalSinkGrant::new([
            Sensitivity::Public,
            Sensitivity::Internal,
            Sensitivity::Confidential,
        ])),
    );

    let secret = SensitivitySet::from_label(Sensitivity::Secret);
    let remote_err = authorize_model_sink(
        &registry,
        "llm.ask",
        "https://api.openai.com/v1/responses",
        false,
        &secret,
    )
    .unwrap_err();
    assert_eq!(
        remote_err.downcast_ref::<PolicyError>(),
        Some(&PolicyError::DataFlowDenied)
    );

    let local_err = authorize_model_sink(
        &registry,
        "llm.ask",
        "http://127.0.0.1:11434/v1",
        false,
        &secret,
    )
    .unwrap_err();
    assert_eq!(
        local_err.downcast_ref::<PolicyError>(),
        Some(&PolicyError::DataFlowDenied)
    );

    // Mixed Secret + Public never downgrades to Public.
    let mixed = SensitivitySet::from_labels([Sensitivity::Public, Sensitivity::Secret]);
    assert_eq!(
        authorize_model_sink(
            &registry,
            "llm.ask",
            "https://api.openai.com/v1/responses",
            false,
            &mixed
        )
        .unwrap_err()
        .downcast_ref::<PolicyError>(),
        Some(&PolicyError::DataFlowDenied)
    );
}

#[test]
fn fixture_mode_exempts_data_flow_checks() {
    let registry = model_registry();
    registry.set_host_state(data_flow_policy(
        r#"{"version":1,"remote_sinks":{"https://api.typesafe.ai":{"allow":["public"]}}}"#,
    ));
    set_local_sink_policy(&registry, Some(LocalSinkGrant::new([Sensitivity::Public])));

    let jev = registry.resolve("jev.classify").unwrap().clone();
    let unknown = SensitivitySet::from_label(Sensitivity::Unknown);
    let secret = SensitivitySet::from_label(Sensitivity::Secret);

    // Per-call fixture replay is always allowed without egress.
    let fixture_params = BTreeMap::from([
        ("question".to_owned(), Value::String("urgent?".to_owned())),
        ("fixture".to_owned(), Value::String("reply.json".to_owned())),
    ]);
    assert!(authorize_model_endpoint_params(
        &registry,
        &jev,
        &fixture_params,
        &BTreeMap::new(),
        &secret
    )
    .is_ok());

    // Direct sink check reports `fixture` class.
    let decision = authorize_model_sink(
        &registry,
        "jev.classify",
        "https://api.typesafe.ai/v1/systemone",
        true,
        &unknown,
    )
    .unwrap();
    assert_eq!(decision.sink_class, ModelSinkClass::Fixture);
    assert!(decision.allowed);

    // Run-scoped fixture directory also exempts calls with no own `fixture` param.
    set_run_model_fixture_dir(&registry, Some("fixtures")).unwrap();
    let plain_params =
        BTreeMap::from([("question".to_owned(), Value::String("urgent?".to_owned()))]);
    assert!(authorize_model_endpoint_params(
        &registry,
        &jev,
        &plain_params,
        &BTreeMap::new(),
        &unknown
    )
    .is_ok());
}

#[test]
fn persistence_checkpoint_and_cache_enforce_data_flow_policy() {
    let public = SensitivitySet::from_label(Sensitivity::Public);
    let internal = SensitivitySet::from_label(Sensitivity::Internal);
    let confidential = SensitivitySet::from_label(Sensitivity::Confidential);
    let unknown = SensitivitySet::from_label(Sensitivity::Unknown);
    let secret = SensitivitySet::from_label(Sensitivity::Secret);

    // Without a policy, secret is still refused as plaintext.
    let plain = model_registry();
    assert_eq!(
        authorize_checkpoint_persistence(&plain, "llm.ask", &secret)
            .unwrap_err()
            .downcast_ref::<PolicyError>(),
        Some(&PolicyError::SecretPersistenceDenied)
    );
    assert_eq!(
        authorize_cache_persistence(&plain, "llm.ask", &secret)
            .unwrap_err()
            .downcast_ref::<PolicyError>(),
        Some(&PolicyError::SecretPersistenceDenied)
    );

    // Active policy with only `internal` cache grant and no checkpoint grant.
    let restricted = model_registry();
    restricted.set_host_state(data_flow_policy(
        r#"{"version":1,"persistence":{"cache":["internal"]}}"#,
    ));
    assert!(authorize_checkpoint_persistence(&restricted, "llm.ask", &public).is_ok());
    assert_eq!(
        authorize_checkpoint_persistence(&restricted, "llm.ask", &confidential)
            .unwrap_err()
            .downcast_ref::<PolicyError>(),
        Some(&PolicyError::PersistenceDenied)
    );
    assert_eq!(
        authorize_checkpoint_persistence(&restricted, "llm.ask", &unknown)
            .unwrap_err()
            .downcast_ref::<PolicyError>(),
        Some(&PolicyError::PersistenceDenied)
    );
    assert!(authorize_cache_persistence(&restricted, "llm.ask", &internal).is_ok());
    assert_eq!(
        authorize_cache_persistence(&restricted, "llm.ask", &confidential)
            .unwrap_err()
            .downcast_ref::<PolicyError>(),
        Some(&PolicyError::PersistenceDenied)
    );

    // Granting `confidential` on `persistence.checkpoint` allows it, while
    // `secret` remains refused.
    let granted = model_registry();
    granted.set_host_state(data_flow_policy(
        r#"{"version":1,"persistence":{"checkpoint":["confidential"]}}"#,
    ));
    assert!(authorize_checkpoint_persistence(&granted, "llm.ask", &confidential).is_ok());
    assert_eq!(
        authorize_checkpoint_persistence(&granted, "llm.ask", &secret)
            .unwrap_err()
            .downcast_ref::<PolicyError>(),
        Some(&PolicyError::SecretPersistenceDenied)
    );
}

#[test]
fn local_sink_policy_json_parsing_is_strict() {
    let parsed = parse_local_sink_from_policy_json(
        br#"{"version":1,"local":{"allow":["public","internal","confidential"]}}"#,
    )
    .unwrap()
    .expect("local grant present");
    assert_eq!(
        parsed.allow,
        BTreeSet::from([
            Sensitivity::Public,
            Sensitivity::Internal,
            Sensitivity::Confidential,
        ])
    );

    assert!(parse_local_sink_from_policy_json(br#"{"version":1}"#)
        .unwrap()
        .is_none());

    for invalid in [
        r#"{"version":1,"local":{"allow":[]}}"#,
        r#"{"version":1,"local":{"allow":["public"],"extra":true}}"#,
        r#"{"version":1,"local":{"allow":["bogus"]}}"#,
        r#"[]"#,
    ] {
        assert!(
            parse_local_sink_from_policy_json(invalid.as_bytes()).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn llm_manifests_declare_capabilities_effects_and_ports_and_validate() {
    let registry = model_registry();
    let jev = registry.resolve("jev.classify").unwrap();
    let jev_contract = jev.execution_contract().expect("jev contract");

    for name in ["llm.ask", "llm.extract"] {
        let manifest = registry.resolve(name).expect("manifest resolves");
        let contract = manifest.execution_contract().expect("contract present");
        assert_eq!(contract.version, 1, "{name}");
        assert_eq!(contract.capabilities, jev_contract.capabilities, "{name}");
        assert_eq!(contract.effects, jev_contract.effects, "{name}");

        let ports = contract.ports.as_ref().expect("ports declared");
        assert_eq!(
            ports.inputs["stdin"].sensitivity,
            Sensitivity::Unknown,
            "{name}"
        );
        assert_eq!(
            ports.inputs["instruction"].sensitivity,
            Sensitivity::Unknown,
            "{name}"
        );
        assert_eq!(
            ports.inputs["env_file"].sensitivity,
            Sensitivity::Unknown,
            "{name}"
        );
        assert_eq!(
            ports.inputs["fixture"].sensitivity,
            Sensitivity::Unknown,
            "{name}"
        );
        assert_eq!(
            ports.inputs["model"].sensitivity,
            Sensitivity::Public,
            "{name}"
        );
        assert_eq!(
            ports.inputs["endpoint"].sensitivity,
            Sensitivity::Public,
            "{name}"
        );
        assert_eq!(
            ports.outputs["value"].sensitivity,
            Sensitivity::Unknown,
            "{name}"
        );
        if name == "llm.extract" {
            assert_eq!(
                ports.inputs["schema"].sensitivity,
                Sensitivity::Unknown,
                "{name}"
            );
        }
    }
}

#[cfg(feature = "model")]
mod model_integration {
    use super::*;
    use flow::models::{endpoint_sink_class, validate_endpoint};
    use serde_json::{json, Value as JsonValue};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::Duration;

    const HELPER: &str = env!("CARGO_BIN_EXE_execute-model");

    #[test]
    fn loopback_fake_server_routes_as_local_and_withholds_default_provider_key() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://127.0.0.1:{}/v1", addr.port());
        validate_endpoint(&endpoint).unwrap();
        assert_eq!(endpoint_sink_class(&endpoint, false), ModelSinkClass::Local);
        assert_eq!(
            endpoint_sink_class(&endpoint, true),
            ModelSinkClass::Fixture
        );
        assert_eq!(
            endpoint_sink_class("https://api.openai.com/v1/responses", false),
            ModelSinkClass::Remote
        );

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).expect("read request");
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            let body = serde_json::to_vec(&json!({
                "model": "local-model",
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "classified-local"}
                }],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
            }))
            .unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
            request
        });

        let mut child = Command::new(HELPER)
            .args([
                "generate",
                "--provider",
                "openai",
                "--api",
                "chat_completions",
                "--model",
                "local-model",
                "--instruction",
                "say ok",
                "--endpoint",
                &endpoint,
            ])
            .env("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")
            .env("OPENAI_API_KEY", "sk-must-never-go-to-loopback")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn execute-model");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"confidential input")
            .unwrap();
        let output = child.wait_with_output().expect("wait execute-model");
        let raw_request = server.join().expect("server thread");

        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !raw_request.to_ascii_lowercase().contains("authorization:"),
            "default provider key must not be sent to loopback: {raw_request}"
        );
        assert!(!raw_request.contains("sk-must-never-go-to-loopback"));
        let result: JsonValue = serde_json::from_slice(&output.stdout).expect("json output");
        assert_eq!(result["transport"], "http_loopback");
        assert_eq!(result["text"], "classified-local");
    }
}
