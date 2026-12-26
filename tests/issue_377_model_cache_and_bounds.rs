#![cfg(feature = "model")]
//! Issue 377 (and local Jev backend #376): latency/wall-time caps, reservation
//! accounting under concurrency, content-addressed fixture replay hit/miss/invalidation,
//! manifest caching flags, request bounds, and currently registered model diagnostics.

use flow::models::{
    diagnostic, fixture_miss_field, lint_fixture_dir, parse_model_budget, resolve_local_backend,
    BudgetLimit, BudgetUsage, CallEstimate, CallOutcome, LocalBackendKind, RunModelBudget,
    LOCAL_DECISION_PROMPT_VERSION,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::sync::Barrier;
use std::time::Duration;

fn canonical_hash(request: &Value) -> String {
    let bytes = serde_json::to_vec(request).unwrap();
    Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn write_hashed_fixture(dir: &Path, request: &Value, response: &Value) -> String {
    let name = format!("{}.json", canonical_hash(request));
    fs::write(
        dir.join(&name),
        serde_json::to_vec(&json!({
            "expected_request": request,
            "response": response,
        }))
        .unwrap(),
    )
    .unwrap();
    name
}

fn jev_choice_response(model: &str, choice: &str, confidence: f64, other: &str) -> Value {
    json!({
        "model": model,
        "answers": {
            "decision": {
                "type": "choice",
                "choice": choice,
                "confidence": confidence,
                "probabilities": {
                    choice: confidence,
                    other: 1.0 - confidence,
                },
            },
        },
        "usage": {
            "input_tokens": 5,
            "output_tokens": 2,
        },
    })
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn seconds_budget_refuses_next_call_once_settled_wall_time_reaches_limit() {
    let budget = RunModelBudget::new(parse_model_budget("seconds=5").unwrap());

    let first = budget.reserve(CallEstimate { max_tokens: 10 }).unwrap();
    budget.settle(
        first,
        CallOutcome::Reported { total_tokens: 4 },
        Duration::from_millis(2500),
    );
    assert_eq!(
        budget.usage(),
        BudgetUsage {
            calls: 1,
            tokens: 4,
            seconds: 2,
        }
    );

    let second = budget.reserve(CallEstimate { max_tokens: 10 }).unwrap();
    budget.settle(
        second,
        CallOutcome::Reported { total_tokens: 6 },
        Duration::from_millis(2500),
    );
    assert_eq!(
        budget.usage(),
        BudgetUsage {
            calls: 2,
            tokens: 10,
            seconds: 5,
        }
    );

    let error = budget.reserve(CallEstimate { max_tokens: 1 }).unwrap_err();
    assert_eq!(error.limit(), BudgetLimit::Seconds);
    assert_eq!((error.configured(), error.used()), (5, 5));
    assert_eq!(
        diagnostic(&anyhow::Error::from(error)),
        "model_budget_exhausted"
    );
}

#[test]
fn subsecond_elapsed_times_accumulate_before_triggering_seconds_limit() {
    let budget = RunModelBudget::new(parse_model_budget("seconds=1").unwrap());

    for _ in 0..2 {
        let reservation = budget.reserve(CallEstimate { max_tokens: 1 }).unwrap();
        budget.settle(
            reservation,
            CallOutcome::Reported { total_tokens: 1 },
            Duration::from_millis(600),
        );
    }
    let error = budget.reserve(CallEstimate { max_tokens: 1 }).unwrap_err();
    assert_eq!(error.limit(), BudgetLimit::Seconds);
    assert_eq!((error.configured(), error.used()), (1, 1));
}

#[test]
fn release_returns_calls_and_tokens_without_adding_wall_time() {
    let budget = RunModelBudget::new(parse_model_budget("calls=1,tokens=500,seconds=1").unwrap());
    let reservation = budget.reserve(CallEstimate { max_tokens: 500 }).unwrap();
    budget.release(reservation);
    assert_eq!(budget.usage(), BudgetUsage::default());

    let retry = budget.reserve(CallEstimate { max_tokens: 500 }).unwrap();
    budget.settle(
        retry,
        CallOutcome::Reported { total_tokens: 42 },
        Duration::ZERO,
    );
    assert_eq!(
        budget.usage(),
        BudgetUsage {
            calls: 1,
            tokens: 42,
            seconds: 0,
        }
    );
}

#[test]
fn dropping_unsettled_reservation_keeps_full_token_charge() {
    let budget = RunModelBudget::new(parse_model_budget("tokens=700").unwrap());
    {
        let _unsettled = budget.reserve(CallEstimate { max_tokens: 400 }).unwrap();
    }
    let error = budget
        .reserve(CallEstimate { max_tokens: 301 })
        .unwrap_err();
    assert_eq!(error.limit(), BudgetLimit::Tokens);
    assert_eq!((error.configured(), error.used()), (700, 400));

    let fit = budget.reserve(CallEstimate { max_tokens: 300 }).unwrap();
    budget.settle(
        fit,
        CallOutcome::Reported { total_tokens: 300 },
        Duration::ZERO,
    );
    assert_eq!(budget.usage().tokens, 700);
}

#[test]
fn parallel_threads_enforce_combined_call_and_token_limits() {
    let budget = RunModelBudget::new(parse_model_budget("calls=3,tokens=1000").unwrap());
    let barrier = Barrier::new(8);
    let granted: usize = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    match budget.reserve(CallEstimate { max_tokens: 400 }) {
                        Ok(reservation) => {
                            // Keep the reservation held so the race tests the peak bound.
                            std::mem::forget(reservation);
                            1
                        }
                        Err(_) => 0,
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .sum()
    });
    assert_eq!(granted, 2);
    assert_eq!(budget.usage().calls, 2);
    assert_eq!(budget.usage().tokens, 800);
}

#[test]
fn fixture_dir_content_addressed_replay_hit_miss_and_invalidation() {
    let directory = tempfile::tempdir().unwrap();
    let dir_str = directory.path().to_str().unwrap();

    let request = json!({
        "provider": "jev",
        "kind": "classify",
        "model": "jev-latest",
        "state": "disk full",
        "question": "Urgent?",
        "labels": ["urgent", "other"],
        "minimum": 50,
    });
    let response = jev_choice_response("jev-latest", "urgent", 0.9, "other");
    let fixture_name = write_hashed_fixture(directory.path(), &request, &response);
    assert!(lint_fixture_dir(dir_str).unwrap().is_empty());

    // Exact match replays cleanly from the content-addressed directory.
    let base_args = strings(&[
        "classify",
        "--provider",
        "jev",
        "--question",
        "Urgent?",
        "--labels",
        "urgent",
        "other",
        "--minimum",
        "50",
        "--fixture-dir",
        dir_str,
    ]);
    let mut output = Vec::new();
    flow::models::run(&base_args, &mut &b"disk full"[..], &mut output).unwrap();
    let parsed: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(parsed["transport"], "fixture");
    assert_eq!(parsed["label"], "urgent");
    assert_eq!(parsed["accepted"], true);
    assert_eq!(parsed["usage"]["total_tokens"], 7);

    // Changing input state produces a miss naming only `state`.
    let state_err =
        flow::models::run(&base_args, &mut &b"all ok"[..], &mut Vec::new()).unwrap_err();
    assert_eq!(diagnostic(&state_err), "fixture_missing");
    assert_eq!(fixture_miss_field(&state_err), Some("state"));

    // Changing the question produces a miss naming only `question`.
    let mut changed_question = base_args.clone();
    changed_question[4] = "Critical?".to_owned();
    let question_err =
        flow::models::run(&changed_question, &mut &b"disk full"[..], &mut Vec::new()).unwrap_err();
    assert_eq!(diagnostic(&question_err), "fixture_missing");
    assert_eq!(fixture_miss_field(&question_err), Some("question"));

    // Changing the confidence minimum produces a miss naming only `minimum`.
    let mut changed_minimum = base_args.clone();
    changed_minimum[9] = "95".to_owned();
    let minimum_err =
        flow::models::run(&changed_minimum, &mut &b"disk full"[..], &mut Vec::new()).unwrap_err();
    assert_eq!(diagnostic(&minimum_err), "fixture_missing");
    assert_eq!(fixture_miss_field(&minimum_err), Some("minimum"));

    // Mutating the recorded request invalidates the file name and is caught by lint.
    let stale_request = json!({
        "provider": "jev",
        "kind": "classify",
        "model": "jev-latest",
        "state": "tampered",
        "question": "Urgent?",
        "labels": ["urgent", "other"],
        "minimum": 50,
    });
    fs::write(
        directory.path().join(&fixture_name),
        serde_json::to_vec(&json!({
            "expected_request": stale_request,
            "response": response,
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(directory.path().join("notes.txt"), "not a fixture").unwrap();
    let mut problems = lint_fixture_dir(dir_str).unwrap();
    problems.sort();
    let mut expected = vec![fixture_name, "notes.txt".to_owned()];
    expected.sort();
    assert_eq!(problems, expected);
}

#[test]
fn fixture_and_fixture_dir_are_mutually_exclusive() {
    let args = strings(&[
        "classify",
        "--provider",
        "jev",
        "--question",
        "Urgent?",
        "--labels",
        "urgent",
        "other",
        "--fixture",
        "single.json",
        "--fixture-dir",
        "fixtures",
    ]);
    let error = flow::models::run(&args, &mut &b"disk full"[..], &mut Vec::new()).unwrap_err();
    assert_eq!(diagnostic(&error), "configuration");
}

#[test]
fn model_manifests_disable_generic_cache_and_expose_bounds() {
    let manifests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    for name in [
        "jev.classify.json",
        "jev.judge.json",
        "jev.score.json",
        "jev.ask.json",
        "llm.ask.json",
        "llm.extract.json",
    ] {
        let content = fs::read_to_string(manifests_dir.join(name)).unwrap();
        let manifest: Value = serde_json::from_str(&content).unwrap();
        assert_eq!(
            manifest["cacheable"], false,
            "{name} must not opt into the pure-result cache"
        );
        assert_eq!(
            manifest["uncertain_on_failure"], true,
            "{name} must mark failed calls uncertain"
        );
        assert!(manifest["parameters"]["timeout_ms"].is_object(), "{name}");
        assert!(manifest["parameters"]["max_bytes"].is_object(), "{name}");
    }

    for decision in ["jev.classify.json", "jev.judge.json", "jev.score.json"] {
        let manifest: Value =
            serde_json::from_str(&fs::read_to_string(manifests_dir.join(decision)).unwrap())
                .unwrap();
        assert_eq!(manifest["parameters"]["timeout_ms"]["minimum"], 1);
        assert_eq!(manifest["parameters"]["timeout_ms"]["maximum"], 300_000);
        assert_eq!(manifest["parameters"]["max_bytes"]["minimum"], 1);
        assert_eq!(manifest["parameters"]["max_bytes"]["maximum"], 16_777_216);
        assert!(manifest["parameters"]["endpoint"].is_object(), "{decision}");
        assert!(
            manifest["parameters"]["api_key_env"].is_object(),
            "{decision}"
        );
        assert_eq!(
            manifest["parameters"]["api"]["enum"],
            json!(["chat_completions", "ollama"]),
            "{decision}"
        );
    }

    for llm in ["llm.ask.json", "llm.extract.json"] {
        let manifest: Value =
            serde_json::from_str(&fs::read_to_string(manifests_dir.join(llm)).unwrap()).unwrap();
        assert_eq!(manifest["parameters"]["max_tokens"]["minimum"], 1);
        assert_eq!(manifest["parameters"]["max_tokens"]["maximum"], 65_536);
        assert_eq!(manifest["parameters"]["timeout_ms"]["minimum"], 1);
        assert_eq!(manifest["parameters"]["timeout_ms"]["maximum"], 300_000);
        assert_eq!(manifest["parameters"]["max_bytes"]["minimum"], 1);
        assert_eq!(manifest["parameters"]["max_bytes"]["maximum"], 16_777_216);
    }
}

#[test]
fn execute_model_rejects_out_of_bounds_timeout_max_bytes_and_max_tokens() {
    let cases = [
        vec!["--timeout-ms", "0"],
        vec!["--timeout-ms", "300001"],
        vec!["--max-bytes", "0"],
        vec!["--max-bytes", "16777217"],
        vec!["--max-tokens", "0"],
        vec!["--max-tokens", "65537"],
    ];
    for extra in cases {
        let mut args = strings(&[
            "generate",
            "--provider",
            "openai",
            "--model",
            "gpt-fixture",
            "--instruction",
            "hi",
        ]);
        args.extend(strings(&extra));
        let error = flow::models::run(&args, &mut &b""[..], &mut Vec::new()).unwrap_err();
        assert_eq!(diagnostic(&error), "configuration", "{extra:?}");
    }
}

#[test]
fn local_jev_backend_resolves_endpoints_and_replays_ollama_fixture() {
    let ollama_chat = resolve_local_backend("http://127.0.0.1:11434", None, false).unwrap();
    assert_eq!(ollama_chat.kind, LocalBackendKind::Ollama);
    assert_eq!(ollama_chat.endpoint, "http://127.0.0.1:11434/api/chat");
    assert!(ollama_chat.is_loopback);

    let ollama_gen =
        resolve_local_backend("http://127.0.0.1:11434/api/generate", None, false).unwrap();
    assert_eq!(ollama_gen.kind, LocalBackendKind::Ollama);
    assert_eq!(ollama_gen.endpoint, "http://127.0.0.1:11434/api/generate");

    let compat = resolve_local_backend("http://127.0.0.1:8080/v1", None, false).unwrap();
    assert_eq!(compat.kind, LocalBackendKind::OpenAiCompatible);
    assert_eq!(compat.endpoint, "http://127.0.0.1:8080/v1/chat/completions");

    assert!(resolve_local_backend("http://example.com:11434", None, false).is_err());
    assert!(resolve_local_backend("https://example.com/v1", None, false).is_err());

    let directory = tempfile::tempdir().unwrap();
    let dir_str = directory.path().to_str().unwrap();
    let request = json!({
        "provider": "local",
        "kind": "classify",
        "model": "local",
        "state": "invoice #42",
        "question": "Route ticket?",
        "minimum": 50,
        "api": "ollama",
        "prompt_version": LOCAL_DECISION_PROMPT_VERSION,
        "labels": ["billing", "support"],
    });
    let response = json!({
        "model": "llama3",
        "done": true,
        "prompt_eval_count": 8,
        "eval_count": 4,
        "message": {
            "role": "assistant",
            "content": "{\"label\":\"billing\",\"confidence\":0.9}",
        },
    });
    write_hashed_fixture(directory.path(), &request, &response);

    let args = strings(&[
        "classify",
        "--provider",
        "jev",
        "--endpoint",
        "http://127.0.0.1:11434",
        "--question",
        "Route ticket?",
        "--labels",
        "billing",
        "support",
        "--minimum",
        "50",
        "--fixture-dir",
        dir_str,
    ]);
    let mut output = Vec::new();
    flow::models::run(&args, &mut &b"invoice #42"[..], &mut output).unwrap();
    let parsed: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(parsed["provider"], "local");
    assert_eq!(parsed["model"], "llama3");
    assert_eq!(parsed["transport"], "fixture");
    assert_eq!(parsed["label"], "billing");
    assert_eq!(parsed["confidence_percent"], 90);
    assert_eq!(parsed["accepted"], true);
    assert_eq!(parsed["usage"]["total_tokens"], 12);
}

#[test]
fn model_lint_diagnostics_are_registered() {
    for code in [
        "model.result_unchecked",
        "model.threshold_missing",
        "model.text_to_command",
    ] {
        let info = flow::diagnostics::code_info(code)
            .unwrap_or_else(|| panic!("expected registered diagnostic {code}"));
        assert_eq!(info.family, "lint", "{code}");
    }
}
