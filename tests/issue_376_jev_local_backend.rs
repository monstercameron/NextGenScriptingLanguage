#![cfg(feature = "model")]
//! Integration tests for issue #376: local OpenAI-compatible and Ollama backends
//! for `jev.classify`, `jev.judge`, and `jev.score`.

use flow::models::{
    resolve_local_backend, validate_endpoint, LocalBackendKind, LOCAL_DECISION_PROMPT_VERSION,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

const HELPER: &str = env!("CARGO_BIN_EXE_execute-model");

struct CapturedRequest {
    path: String,
    headers: String,
    body: Value,
}

fn read_http_request(stream: &mut TcpStream) -> CapturedRequest {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).expect("read request bytes");
        assert!(read > 0, "client closed before sending HTTP headers");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let first_line = head.lines().next().expect("HTTP request line");
    let path = first_line
        .split_whitespace()
        .nth(1)
        .expect("HTTP request path")
        .to_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).expect("read request body");
        assert!(read > 0, "client closed before sending full body");
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body_bytes = &buffer[header_end..header_end + content_length];
    let body: Value = serde_json::from_slice(body_bytes).expect("request JSON body");
    CapturedRequest {
        path,
        headers: head.to_ascii_lowercase(),
        body,
    }
}

fn serve_once(response_body: Value) -> (String, thread::JoinHandle<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let body_bytes = serde_json::to_vec(&response_body).expect("encode response JSON");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept loopback connection");
        let captured = read_http_request(&mut stream);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body_bytes.len()
        );
        stream.write_all(head.as_bytes()).expect("write headers");
        stream.write_all(&body_bytes).expect("write body");
        captured
    });
    (base, handle)
}

fn run_helper(args: &[&str], input: &str, envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(HELPER);
    cmd.args(args)
        .env_remove("EXECUTE_MODELS_OFFLINE")
        .env_remove("EXECUTE_MODEL_ALLOW_LOOPBACK")
        .env_remove("EXECUTE_MODEL_GRANTED_ORIGIN")
        .env_remove("OPENAI_API_KEY")
        .env_remove("JEV_API_KEY")
        .env_remove("TYPESAFE_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().expect("spawn execute-model");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(input.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait execute-model")
}

fn parse_success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("normalized JSON output")
}

fn assert_failure(output: Output, expected_class: &str) {
    assert!(
        !output.status.success(),
        "expected failure {expected_class}, stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stdout.is_empty(),
        "stdout must be empty on failure: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        format!("execute-model: {expected_class}")
    );
}

#[test]
fn resolve_local_backend_handles_loopback_paths_and_refuses_non_loopback() {
    let openai_v1 = resolve_local_backend("http://127.0.0.1:8080/v1", None, false).unwrap();
    assert_eq!(openai_v1.kind, LocalBackendKind::OpenAiCompatible);
    assert_eq!(
        openai_v1.endpoint,
        "http://127.0.0.1:8080/v1/chat/completions"
    );
    assert_eq!(openai_v1.base_url, "http://127.0.0.1:8080/v1");
    assert!(openai_v1.is_loopback);

    let openai_full = resolve_local_backend(
        "http://[::1]:8080/v1/chat/completions",
        Some("chat_completions"),
        false,
    )
    .unwrap();
    assert_eq!(openai_full.kind, LocalBackendKind::OpenAiCompatible);
    assert_eq!(
        openai_full.endpoint,
        "http://[::1]:8080/v1/chat/completions"
    );
    assert!(openai_full.is_loopback);

    let openai_root =
        resolve_local_backend("http://localhost:8000", Some("chat_completions"), false).unwrap();
    assert_eq!(
        openai_root.endpoint,
        "http://localhost:8000/v1/chat/completions"
    );

    let ollama_default = resolve_local_backend("http://127.0.0.1:11434", None, false).unwrap();
    assert_eq!(ollama_default.kind, LocalBackendKind::Ollama);
    assert_eq!(ollama_default.endpoint, "http://127.0.0.1:11434/api/chat");
    assert_eq!(ollama_default.base_url, "http://127.0.0.1:11434");

    let ollama_generate =
        resolve_local_backend("http://localhost:11434/api/generate", None, false).unwrap();
    assert_eq!(ollama_generate.kind, LocalBackendKind::Ollama);
    assert_eq!(
        ollama_generate.endpoint,
        "http://localhost:11434/api/generate"
    );

    let ollama_openai_compat =
        resolve_local_backend("http://127.0.0.1:11434/v1", Some("chat_completions"), false)
            .unwrap();
    assert_eq!(
        ollama_openai_compat.kind,
        LocalBackendKind::OpenAiCompatible
    );
    assert_eq!(
        ollama_openai_compat.endpoint,
        "http://127.0.0.1:11434/v1/chat/completions"
    );

    for bad in [
        "https://api.example.com/v1",
        "http://example.com/v1",
        "http://10.0.0.1:8080/v1",
        "http://169.254.169.254/v1",
        "http://localhost.evil/v1",
        "http://127.0.0.1:8080/v1?key=secret",
    ] {
        assert!(
            resolve_local_backend(bad, Some("chat_completions"), false).is_err(),
            "should refuse {bad}"
        );
    }

    assert!(validate_endpoint("https://api.example.com/v1").is_ok());
    let remote =
        resolve_local_backend("https://api.example.com/v1", Some("chat_completions"), true)
            .unwrap();
    assert!(!remote.is_loopback);
    assert_eq!(
        remote.endpoint,
        "https://api.example.com/v1/chat/completions"
    );

    assert!(resolve_local_backend("http://127.0.0.1:8080/v1", Some("responses"), false).is_err());
    assert!(resolve_local_backend("http://10.0.0.1:8080/v1", None, true).is_err());
}

#[test]
fn openai_compat_classify_logprobs_happy_path_and_low_confidence() {
    let response = json!({
        "model": "llama-local",
        "choices": [{
            "index": 0,
            "finish_reason": "length",
            "message": { "role": "assistant", "content": "A" },
            "logprobs": {
                "content": [{
                    "token": "A",
                    "logprob": 0.75f64.ln(),
                    "top_logprobs": [
                        { "token": "A", "logprob": 0.75f64.ln() },
                        { "token": "B", "logprob": 0.25f64.ln() }
                    ]
                }]
            }
        }],
        "usage": { "prompt_tokens": 12, "completion_tokens": 1, "total_tokens": 13 }
    });
    let (base, server) = serve_once(response.clone());
    let endpoint = format!("{base}/v1");
    let result = parse_success(run_helper(
        &[
            "classify",
            "--provider",
            "jev",
            "--api",
            "chat_completions",
            "--model",
            "llama-local",
            "--question",
            "Route this ticket",
            "--labels",
            "urgent",
            "other",
            "--minimum",
            "70",
            "--endpoint",
            &endpoint,
        ],
        "production outage",
        &[
            ("EXECUTE_MODEL_ALLOW_LOOPBACK", "1"),
            ("OPENAI_API_KEY", "sk-must-not-leak"),
            ("JEV_API_KEY", "jev-must-not-leak"),
        ],
    ));
    let req = server.join().unwrap();
    assert_eq!(req.path, "/v1/chat/completions");
    assert!(!req.headers.contains("authorization:"));
    assert_eq!(req.body["logprobs"], true);
    assert_eq!(req.body["top_logprobs"], 2);
    assert_eq!(req.body["temperature"], 0);
    assert!(req.body["response_format"].is_object());
    assert_eq!(result["protocol"], "execute.model/1");
    assert_eq!(result["provider"], "local");
    assert_eq!(result["kind"], "classify");
    assert_eq!(result["transport"], "http_loopback");
    assert_eq!(result["label"], "urgent");
    assert!(
        (74..=75).contains(&result["confidence_percent"].as_u64().unwrap()),
        "got {}",
        result["confidence_percent"]
    );
    assert_eq!(result["accepted"], true);
    assert_eq!(result["usage"]["total_tokens"], 13);

    // Below minimum -> accepted: false.
    let (base, server) = serve_once(response);
    let endpoint = format!("{base}/v1");
    let low = parse_success(run_helper(
        &[
            "classify",
            "--provider",
            "jev",
            "--api",
            "chat_completions",
            "--model",
            "llama-local",
            "--question",
            "Route this ticket",
            "--labels",
            "urgent",
            "other",
            "--minimum",
            "90",
            "--endpoint",
            &endpoint,
        ],
        "production outage",
        &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
    ));
    let _ = server.join().unwrap();
    assert_eq!(low["label"], "urgent");
    assert!(
        (74..=75).contains(&low["confidence_percent"].as_u64().unwrap()),
        "got {}",
        low["confidence_percent"]
    );
    assert_eq!(low["accepted"], false);
}

#[test]
fn openai_compat_classify_structured_fallback_and_refusals() {
    let ok = json!({
        "model": "llama-local",
        "choices": [{
            "index": 0,
            "finish_reason": "stop",
            "message": { "role": "assistant", "content": r#"{"label":"other","confidence":0.62}"# }
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 8 }
    });
    let (base, server) = serve_once(ok);
    let endpoint = format!("{base}/v1");
    let result = parse_success(run_helper(
        &[
            "classify",
            "--provider",
            "jev",
            "--api",
            "chat_completions",
            "--question",
            "Route",
            "--labels",
            "urgent",
            "other",
            "--minimum",
            "80",
            "--endpoint",
            &endpoint,
        ],
        "fyi",
        &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
    ));
    let _ = server.join().unwrap();
    assert_eq!(result["provider"], "local");
    assert_eq!(result["label"], "other");
    assert_eq!(result["confidence_percent"], 62);
    assert_eq!(result["accepted"], false);
    assert_eq!(result["usage"]["total_tokens"], 18);

    // Out-of-set label in structured JSON.
    let out_of_set = json!({
        "model": "llama-local",
        "choices": [{
            "index": 0,
            "finish_reason": "stop",
            "message": { "role": "assistant", "content": r#"{"label":"invented","confidence":0.99}"# }
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 8, "total_tokens": 18 }
    });
    let (base, server) = serve_once(out_of_set);
    let endpoint = format!("{base}/v1");
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "chat_completions",
                "--question",
                "Route",
                "--labels",
                "urgent",
                "other",
                "--endpoint",
                &endpoint,
            ],
            "fyi",
            &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
        ),
        "provider_output",
    );
    let _ = server.join().unwrap();

    // Out-of-set content token alongside logprobs.
    let bad_content = json!({
        "model": "llama-local",
        "choices": [{
            "index": 0,
            "finish_reason": "length",
            "message": { "role": "assistant", "content": "Z" },
            "logprobs": {
                "content": [{
                    "token": "Z",
                    "logprob": -0.1,
                    "top_logprobs": [{ "token": "A", "logprob": -0.2 }]
                }]
            }
        }],
        "usage": { "prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6 }
    });
    let (base, server) = serve_once(bad_content);
    let endpoint = format!("{base}/v1");
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "chat_completions",
                "--question",
                "Route",
                "--labels",
                "urgent",
                "other",
                "--endpoint",
                &endpoint,
            ],
            "fyi",
            &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
        ),
        "provider_output",
    );
    let _ = server.join().unwrap();

    // Malformed JSON without logprobs.
    let malformed = json!({
        "model": "llama-local",
        "choices": [{
            "index": 0,
            "finish_reason": "stop",
            "message": { "role": "assistant", "content": "urgent (definitely)" }
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13 }
    });
    let (base, server) = serve_once(malformed);
    let endpoint = format!("{base}/v1");
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "chat_completions",
                "--question",
                "Route",
                "--labels",
                "urgent",
                "other",
                "--endpoint",
                &endpoint,
            ],
            "fyi",
            &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
        ),
        "provider_output",
    );
    let _ = server.join().unwrap();
}

#[test]
fn openai_compat_judge_and_score_use_logprobs_and_explicit_api_key_env() {
    let judge_response = json!({
        "model": "llama-local",
        "choices": [{
            "index": 0,
            "finish_reason": "length",
            "message": { "role": "assistant", "content": "B" },
            "logprobs": {
                "content": [{
                    "token": "B",
                    "logprob": 0.8f64.ln(),
                    "top_logprobs": [
                        { "token": "A", "logprob": 0.2f64.ln() },
                        { "token": "B", "logprob": 0.8f64.ln() }
                    ]
                }]
            }
        }],
        "usage": { "prompt_tokens": 9, "completion_tokens": 1, "total_tokens": 10 }
    });
    let (base, server) = serve_once(judge_response);
    let endpoint = format!("{base}/v1");
    let judge = parse_success(run_helper(
        &[
            "judge",
            "--provider",
            "jev",
            "--api",
            "chat_completions",
            "--api-key-env",
            "EXECUTE_MODEL_KEY_LOCAL",
            "--model",
            "llama-local",
            "--question",
            "Is this safe?",
            "--minimum",
            "75",
            "--endpoint",
            &endpoint,
        ],
        "rm -rf /",
        &[
            ("EXECUTE_MODEL_ALLOW_LOOPBACK", "1"),
            ("EXECUTE_MODEL_KEY_LOCAL", "local-token"),
        ],
    ));
    let req = server.join().unwrap();
    assert!(req.headers.contains("authorization: bearer local-token"));
    assert_eq!(judge["provider"], "local");
    assert_eq!(judge["kind"], "judge");
    assert_eq!(judge["decision"], false);
    assert_eq!(judge["confidence_percent"], 80);
    assert_eq!(judge["accepted"], true);

    // Score expected value: 0 * 0.2 + 1 * 0.3 + 2 * 0.5 = 1.3.
    let score_response = json!({
        "model": "llama-local",
        "choices": [{
            "index": 0,
            "finish_reason": "length",
            "message": { "role": "assistant", "content": "C" },
            "logprobs": {
                "content": [{
                    "token": "C",
                    "logprob": 0.5f64.ln(),
                    "top_logprobs": [
                        { "token": "A", "logprob": 0.2f64.ln() },
                        { "token": "B", "logprob": 0.3f64.ln() },
                        { "token": "C", "logprob": 0.5f64.ln() }
                    ]
                }]
            }
        }],
        "usage": { "prompt_tokens": 8, "completion_tokens": 1, "total_tokens": 9 }
    });
    let (base, server) = serve_once(score_response);
    let endpoint = format!("{base}/v1");
    let score = parse_success(run_helper(
        &[
            "score",
            "--provider",
            "jev",
            "--api",
            "chat_completions",
            "--model",
            "llama-local",
            "--question",
            "Severity",
            "--levels",
            "low",
            "medium",
            "high",
            "--minimum",
            "60",
            "--act-on",
            "at_least",
            "medium",
            "--endpoint",
            &endpoint,
        ],
        "disk 98% full",
        &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
    ));
    let _ = server.join().unwrap();
    let numeric = score["score"].as_f64().expect("score float");
    assert!((numeric - 1.3).abs() < 1e-9, "got {numeric}");
    assert_eq!(score["confidence_percent"], 50);
    assert_eq!(score["accepted"], false);
    assert_eq!(score["act"], false);
    assert_eq!(score["reason"], "low_confidence");
}

#[test]
fn ollama_chat_and_generate_support_classify_judge_score_and_fail_closed() {
    let chat_response = json!({
        "model": "qwen2.5:3b",
        "done": true,
        "message": {
            "role": "assistant",
            "content": r#"{"label":"bug","confidence":0.88}"#
        },
        "prompt_eval_count": 14,
        "eval_count": 9
    });
    let (base, server) = serve_once(chat_response);
    let result = parse_success(run_helper(
        &[
            "classify",
            "--provider",
            "jev",
            "--api",
            "ollama",
            "--model",
            "qwen2.5:3b",
            "--question",
            "Triage issue",
            "--criteria",
            r#"{"bug":"crash or wrong behavior","docs":"documentation update"}"#,
            "--minimum",
            "80",
            "--act-on",
            "bug",
            "--endpoint",
            &base,
        ],
        "segfault on startup",
        &[
            ("EXECUTE_MODEL_ALLOW_LOOPBACK", "1"),
            ("JEV_API_KEY", "must-not-leak"),
        ],
    ));
    let req = server.join().unwrap();
    assert_eq!(req.path, "/api/chat");
    assert!(!req.headers.contains("authorization:"));
    assert_eq!(req.body["format"], "json");
    assert_eq!(req.body["options"]["temperature"], 0);
    assert_eq!(req.body["options"]["seed"], 0);
    assert_eq!(result["provider"], "local");
    assert_eq!(result["transport"], "http_loopback");
    assert_eq!(result["label"], "bug");
    assert_eq!(result["confidence_percent"], 88);
    assert_eq!(result["accepted"], true);
    assert_eq!(result["act"], true);
    assert_eq!(result["reason"], "accepted");
    assert_eq!(result["usage"]["total_tokens"], 23);

    // Ollama /api/generate shape.
    let gen_response = json!({
        "model": "qwen2.5:3b",
        "done": true,
        "response": r#"{"label":"docs","confidence":0.45}"#,
        "prompt_eval_count": 11,
        "eval_count": 6
    });
    let (base, server) = serve_once(gen_response);
    let endpoint = format!("{base}/api/generate");
    let gen = parse_success(run_helper(
        &[
            "classify",
            "--provider",
            "local",
            "--api",
            "ollama",
            "--model",
            "qwen2.5:3b",
            "--question",
            "Triage issue",
            "--labels",
            "bug",
            "docs",
            "--minimum",
            "70",
            "--endpoint",
            &endpoint,
        ],
        "typo in README",
        &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
    ));
    let req = server.join().unwrap();
    assert_eq!(req.path, "/api/generate");
    assert_eq!(req.body["format"], "json");
    assert_eq!(req.body["options"]["temperature"], 0);
    assert_eq!(req.body["options"]["seed"], 0);
    assert!(req.body["prompt"].is_string());
    assert_eq!(gen["label"], "docs");
    assert_eq!(gen["confidence_percent"], 45);
    assert_eq!(gen["accepted"], false);

    // Ollama judge.
    let judge_response = json!({
        "model": "qwen2.5:3b",
        "done": true,
        "message": { "role": "assistant", "content": r#"{"decision":true,"confidence":0.92}"# },
        "prompt_eval_count": 7,
        "eval_count": 5
    });
    let (base, server) = serve_once(judge_response);
    let judge = parse_success(run_helper(
        &[
            "judge",
            "--provider",
            "jev",
            "--api",
            "ollama",
            "--model",
            "qwen2.5:3b",
            "--question",
            "Needs escalation?",
            "--minimum",
            "80",
            "--endpoint",
            &base,
        ],
        "kernel panic",
        &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
    ));
    let _ = server.join().unwrap();
    assert_eq!(judge["decision"], true);
    assert_eq!(judge["confidence_percent"], 92);
    assert_eq!(judge["accepted"], true);

    // Ollama score with probabilities map.
    let score_response = json!({
        "model": "qwen2.5:3b",
        "done": true,
        "message": {
            "role": "assistant",
            "content": r#"{"probabilities":{"low":0.1,"medium":0.7,"high":0.2}}"#
        },
        "prompt_eval_count": 8,
        "eval_count": 10
    });
    let (base, server) = serve_once(score_response);
    let score = parse_success(run_helper(
        &[
            "score",
            "--provider",
            "jev",
            "--api",
            "ollama",
            "--model",
            "qwen2.5:3b",
            "--question",
            "Impact",
            "--levels",
            "low",
            "medium",
            "high",
            "--minimum",
            "60",
            "--endpoint",
            &base,
        ],
        "slow login",
        &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
    ));
    let _ = server.join().unwrap();
    let numeric = score["score"].as_f64().expect("score float");
    assert!((numeric - 1.1).abs() < 1e-9, "got {numeric}");
    assert_eq!(score["confidence_percent"], 70);
    assert_eq!(score["accepted"], true);

    // Out-of-set label refusal.
    let bad_label = json!({
        "model": "qwen2.5:3b",
        "done": true,
        "message": { "role": "assistant", "content": r#"{"label":"unknown","confidence":0.99}"# }
    });
    let (base, server) = serve_once(bad_label);
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "ollama",
                "--question",
                "Triage",
                "--labels",
                "bug",
                "docs",
                "--endpoint",
                &base,
            ],
            "x",
            &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
        ),
        "provider_output",
    );
    let _ = server.join().unwrap();

    // Malformed JSON refusal.
    let malformed = json!({
        "model": "qwen2.5:3b",
        "done": true,
        "message": { "role": "assistant", "content": "{not json" }
    });
    let (base, server) = serve_once(malformed);
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "ollama",
                "--question",
                "Triage",
                "--labels",
                "bug",
                "docs",
                "--endpoint",
                &base,
            ],
            "x",
            &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
        ),
        "provider_output",
    );
    let _ = server.join().unwrap();
}

#[test]
fn non_loopback_and_ungranted_loopback_endpoints_are_refused() {
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "chat_completions",
                "--question",
                "Route",
                "--labels",
                "a",
                "b",
                "--endpoint",
                "https://api.example.com/v1",
            ],
            "x",
            &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
        ),
        "configuration",
    );
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "ollama",
                "--question",
                "Route",
                "--labels",
                "a",
                "b",
                "--endpoint",
                "http://10.0.0.1:11434",
            ],
            "x",
            &[("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")],
        ),
        "configuration",
    );
    // Live loopback without EXECUTE_MODEL_ALLOW_LOOPBACK is refused.
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "chat_completions",
                "--question",
                "Route",
                "--labels",
                "a",
                "b",
                "--endpoint",
                "http://127.0.0.1:9/v1",
            ],
            "x",
            &[],
        ),
        "configuration",
    );
}

#[test]
fn local_fixture_round_trips_with_prompt_version_in_semantic_request() {
    let dir = tempfile::tempdir().unwrap();
    let fixture_path = dir.path().join("classify.json");
    let expected_request = json!({
        "provider": "local",
        "kind": "classify",
        "api": "chat_completions",
        "prompt_version": LOCAL_DECISION_PROMPT_VERSION,
        "model": "llama-local",
        "state": "disk full",
        "question": "Route",
        "minimum": 60,
        "labels": ["urgent", "other"]
    });
    let response = json!({
        "model": "llama-local",
        "choices": [{
            "index": 0,
            "finish_reason": "length",
            "message": { "role": "assistant", "content": "A" },
            "logprobs": {
                "content": [{
                    "token": "A",
                    "logprob": 0.9f64.ln(),
                    "top_logprobs": [
                        { "token": "A", "logprob": 0.9f64.ln() },
                        { "token": "B", "logprob": 0.1f64.ln() }
                    ]
                }]
            }
        }],
        "usage": { "prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6 }
    });
    std::fs::write(
        &fixture_path,
        serde_json::to_vec(&json!({
            "expected_request": expected_request,
            "response": response
        }))
        .unwrap(),
    )
    .unwrap();
    let result = parse_success(run_helper(
        &[
            "classify",
            "--provider",
            "jev",
            "--api",
            "chat_completions",
            "--model",
            "llama-local",
            "--question",
            "Route",
            "--labels",
            "urgent",
            "other",
            "--minimum",
            "60",
            "--endpoint",
            "http://127.0.0.1:1/v1",
            "--fixture",
            fixture_path.to_str().unwrap(),
        ],
        "disk full",
        &[("EXECUTE_MODELS_OFFLINE", "1")],
    ));
    assert_eq!(result["provider"], "local");
    assert_eq!(result["transport"], "fixture");
    assert_eq!(result["label"], "urgent");
    assert_eq!(result["accepted"], true);

    // Changing prompt_version fails closed with fixture_mismatch.
    let stale_path = dir.path().join("stale.json");
    let mut stale_request = expected_request;
    stale_request["prompt_version"] = json!("jev-local/0");
    std::fs::write(
        &stale_path,
        serde_json::to_vec(&json!({
            "expected_request": stale_request,
            "response": response
        }))
        .unwrap(),
    )
    .unwrap();
    assert_failure(
        run_helper(
            &[
                "classify",
                "--provider",
                "jev",
                "--api",
                "chat_completions",
                "--model",
                "llama-local",
                "--question",
                "Route",
                "--labels",
                "urgent",
                "other",
                "--minimum",
                "60",
                "--endpoint",
                "http://127.0.0.1:1/v1",
                "--fixture",
                stale_path.to_str().unwrap(),
            ],
            "disk full",
            &[("EXECUTE_MODELS_OFFLINE", "1")],
        ),
        "fixture_mismatch",
    );
}
