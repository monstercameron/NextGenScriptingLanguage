//! Issue #378: deterministic redaction applets (`redact.text`, `redact.json`,
//! `redact.restore`), modes (`mask`, `drop-line`/`drop_line`,
//! `keyed-hash`/`keyed_hash`), `require_clean`, golden log corpus, and bounded
//! large-input sanity checks.

use flow::applets::execute_in_cwd;
use flow::redact::{redact_text_with_options, Mode, RedactOptions};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::time::{Duration, Instant};

fn call(operation: &str, args: Value) -> Result<Value, flow::applets::AppletError> {
    let map: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    execute_in_cwd(operation, &map, b"", Path::new("."))
}

fn redact(args: Value) -> Result<Value, flow::applets::AppletError> {
    call("redact.text", args)
}

fn redact_json(args: Value) -> Result<Value, flow::applets::AppletError> {
    call("redact.json", args)
}

fn redact_restore(args: Value) -> Result<Value, flow::applets::AppletError> {
    call("redact.restore", args)
}

fn golden_log_corpus() -> (String, Vec<String>, Vec<String>) {
    let gh_token = concat!("gh", "p_0123456789abcdefABCDEF0123456789abcd");
    let sk_token = concat!("sk_", "live_99887766554433221100aabbccddeeff");
    let aws_key = concat!("AK", "IAIOSFODNN7EXAMPLE");
    let bearer_token = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload1234567890.sigXYZ";
    let url_password = "s3cr3tUrlPassword99";
    let env_secret_db = "db-env-super-secret-value-42";
    let env_secret_app = "app-session-signing-secret-77";
    let ssh_key_body = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ";
    let ssh_block = format!(
        concat!(
            "-----BEGIN OPENSSH PR",
            "IVATE KEY-----\n{}\n\n-----END OPENSSH PR",
            "IVATE KEY-----"
        ),
        ssh_key_body
    );
    let email = "oncall@example.org";
    let ipv4 = "198.51.100.42";
    let ipv6 = "2001:db8::cafe:1";
    let mac = "aa:bb:cc:dd:ee:11";

    let log = format!(
        concat!(
            "2026-10-18T10:00:01Z INFO service starting host=edge\n",
            "2026-10-18T10:00:02Z DEBUG github_token={gh}\n",
            "2026-10-18T10:00:03Z DEBUG stripe_key={sk} aws={aws}\n",
            "2026-10-18T10:00:04Z DEBUG Authorization: Bearer {bearer}\n",
            "2026-10-18T10:00:05Z INFO fetch https://deploy:{upw}@registry.example.org/app\n",
            "2026-10-18T10:00:06Z WARN env DB_PASSWORD={db} APP_SECRET={app}\n",
            "2026-10-18T10:00:07Z INFO alert={email} src={ipv4} src6={ipv6} mac={mac}\n",
            "{ssh}\n",
            "2026-10-18T10:00:08Z INFO repeat={email} token={gh}\n",
            "2026-10-18T10:00:09Z INFO shutdown complete\n"
        ),
        gh = gh_token,
        sk = sk_token,
        aws = aws_key,
        bearer = bearer_token,
        upw = url_password,
        db = env_secret_db,
        app = env_secret_app,
        email = email,
        ipv4 = ipv4,
        ipv6 = ipv6,
        mac = mac,
        ssh = ssh_block,
    );

    let literals = vec![env_secret_db.to_owned(), env_secret_app.to_owned()];
    let planted = vec![
        gh_token.to_owned(),
        sk_token.to_owned(),
        aws_key.to_owned(),
        bearer_token.to_owned(),
        url_password.to_owned(),
        env_secret_db.to_owned(),
        env_secret_app.to_owned(),
        ssh_key_body.to_owned(),
        email.to_owned(),
        ipv4.to_owned(),
        ipv6.to_owned(),
        mac.to_owned(),
    ];
    (log, literals, planted)
}

#[test]
fn require_clean_passes_clean_output() {
    let output = redact(json!({
        "text": "mail ops@example.com key secret-x",
        "literals": ["secret-x"],
        "require_clean": true,
    }))
    .expect("clean output must pass");
    assert_eq!(output["text"], "mail <email-1> key <literal-1>");
}

#[test]
fn require_clean_fails_when_a_value_survives_masking() {
    // The masked text becomes "value <literal-1> here", which still contains the
    // literal text, so the second pass must refuse it.
    let error = match redact(json!({
        "text": "value literal-1 here",
        "literals": ["literal-1"],
        "require_clean": true,
    })) {
        Ok(output) => panic!("leftover must fail the step, got {output}"),
        Err(error) => error,
    };
    assert_eq!(error.code, "not_clean");
    assert!(
        !error.message.contains("literal-1"),
        "the failure must not echo the matched value: {}",
        error.message
    );
}

#[test]
fn require_clean_defaults_to_off() {
    let output = redact(json!({
        "text": "value literal-1 here",
        "literals": ["literal-1"],
    }))
    .expect("without require_clean the redacted text is returned");
    assert_eq!(output["text"], "value <literal-1> here");
}

#[test]
fn require_clean_must_be_a_boolean() {
    assert!(redact(json!({
        "text": "plain",
        "require_clean": "yes",
    }))
    .is_err());
}

#[test]
fn redact_text_omits_map_by_default_and_includes_it_when_requested() {
    let default_out = redact(json!({
        "text": "mail alice@example.com pw hunter2",
        "literals": ["hunter2"],
    }))
    .expect("default redact.text must succeed");
    assert_eq!(default_out["map"], json!({}));
    let serialized = serde_json::to_string(&default_out).unwrap();
    assert!(!serialized.contains("alice@example.com"));
    assert!(!serialized.contains("hunter2"));

    let mapped = redact(json!({
        "text": "mail alice@example.com pw hunter2",
        "literals": ["hunter2"],
        "include_map": true,
    }))
    .expect("include_map redact.text must succeed");
    assert_eq!(
        mapped["map"],
        json!({
            "<email-1>": "alice@example.com",
            "<literal-1>": "hunter2",
        })
    );
    let restored = redact_restore(json!({
        "text": mapped["text"],
        "map": mapped["map"],
    }))
    .expect("restore must round-trip");
    assert_eq!(restored["text"], "mail alice@example.com pw hunter2");
    assert_eq!(restored["document"], Value::Null);
    assert_eq!(restored["replacements"], 2);
}

#[test]
fn drop_line_mode_removes_matching_lines_and_keeps_clean_lines() {
    for mode_name in ["drop-line", "drop_line"] {
        let input = concat!(
            "ok first line\n",
            "secret alice@example.com here\n",
            "ok second line\n",
            "-----BEGIN OPENSSH PR",
            "IVATE KEY-----\n",
            "AAAA\n",
            "\n",
            "-----END OPENSSH PR",
            "IVATE KEY-----\n",
            "ok final line\n"
        );
        let output = redact(json!({
            "text": input,
            "mode": mode_name,
            "include_map": true,
            "require_clean": true,
        }))
        .expect("drop-line must succeed");
        assert_eq!(
            output["text"],
            "ok first line\nok second line\nok final line\n"
        );
        assert_eq!(output["counts"]["email"], 1);
        assert_eq!(output["counts"]["pem_key"], 1);
        assert_eq!(output["dropped_lines"], 5);
        assert_eq!(output["map"], json!({}));
    }
}

#[test]
fn keyed_hash_mode_is_deterministic_domain_separated_and_restorable() {
    let input = "from 10.0.0.1 mail ops@example.com again 10.0.0.1";
    let h1 = redact(json!({
        "text": input,
        "mode": "keyed-hash",
        "hash_key": "unit-test-key-alpha",
        "include_map": true,
        "require_clean": true,
    }))
    .expect("keyed-hash must succeed");
    let h2 = redact(json!({
        "text": input,
        "mode": "keyed_hash",
        "hash_key": "unit-test-key-alpha",
        "include_map": true,
        "require_clean": true,
    }))
    .expect("keyed_hash must succeed");
    let h_other = redact(json!({
        "text": input,
        "mode": "hash",
        "hash_key": "unit-test-key-beta",
        "require_clean": true,
    }))
    .expect("hash alias must succeed");

    assert_eq!(h1["text"], h2["text"]);
    assert_eq!(h1["map"], h2["map"]);
    assert_ne!(h1["text"], h_other["text"]);

    let text = h1["text"].as_str().unwrap();
    assert!(!text.contains("10.0.0.1"));
    assert!(!text.contains("ops@example.com"));
    assert!(text.contains("<ipv4:h:"));
    assert!(text.contains("<email:h:"));
    // Repeated value produces the exact same keyed tag.
    let parts: Vec<&str> = text.split_whitespace().collect();
    assert_eq!(parts[1], parts[5]);

    let restored = redact_restore(json!({
        "text": h1["text"],
        "map": h1["map"],
    }))
    .expect("keyed-hash map must restore deterministically");
    assert_eq!(restored["text"], input);
    assert_eq!(restored["replacements"], 3);
}

#[test]
fn keyed_hash_requires_non_empty_hash_key_and_rejects_unknown_mode() {
    for args in [
        json!({"text": "a@b.com", "mode": "keyed-hash"}),
        json!({"text": "a@b.com", "mode": "keyed_hash", "hash_key": ""}),
        json!({"text": "a@b.com", "mode": "unknown"}),
    ] {
        assert!(redact(args).is_err());
    }
}

#[test]
fn redact_json_redacts_keys_pointers_and_patterns_and_round_trips() {
    let doc = json!({
        "service": "auth",
        "Password": "opaque-password-123",
        "nested": {
            "a/b~c": "escaped-secret",
            "port": 5432,
            "enabled": true,
            "note": "contact ops@example.com or 10.0.0.5"
        },
        "items": [
            {"token": "custom-tok-1"},
            {"msg": "repeat ops@example.com"}
        ],
        "count": 7,
        "ok": true,
        "empty": null
    });
    let redacted = redact_json(json!({
        "document": doc,
        "keys": ["password"],
        "pointers": ["/nested/a~1b~0c", "/nested/port", "/items/0/token"],
        "require_clean": true,
    }))
    .expect("redact.json must succeed");

    let out_doc = &redacted["document"];
    assert_eq!(out_doc["service"], "auth");
    assert_eq!(out_doc["count"], 7);
    assert_eq!(out_doc["ok"], true);
    assert_eq!(out_doc["empty"], Value::Null);
    assert_eq!(out_doc["nested"]["enabled"], true);

    let serialized = serde_json::to_string(out_doc).unwrap();
    for secret in [
        "opaque-password-123",
        "escaped-secret",
        "5432",
        "custom-tok-1",
        "ops@example.com",
        "10.0.0.5",
    ] {
        assert!(
            !serialized.contains(secret),
            "secret {secret:?} leaked in JSON output: {serialized}"
        );
    }
    // Shared numbering: the same email in two fields gets the same placeholder.
    let note = out_doc["nested"]["note"].as_str().unwrap();
    let msg = out_doc["items"][1]["msg"].as_str().unwrap();
    assert!(note.contains("<email-1>"), "note was {note}");
    assert!(msg.contains("<email-1>"), "msg was {msg}");
    assert_eq!(redacted["counts"]["email"], 2);
    assert_eq!(redacted["counts"]["ipv4"], 1);
    assert_eq!(redacted["counts"]["literal"], 4);

    // Round-trip via redact.restore on JSON document.
    let restored = redact_restore(json!({
        "document": out_doc,
        "map": redacted["map"],
    }))
    .expect("redact.restore on document must succeed");
    assert_eq!(restored["text"], Value::Null);
    assert_eq!(restored["document"]["Password"], "opaque-password-123");
    assert_eq!(restored["document"]["nested"]["a/b~c"], "escaped-secret");
    assert_eq!(restored["document"]["nested"]["port"], "5432");
    assert_eq!(
        restored["document"]["nested"]["note"],
        "contact ops@example.com or 10.0.0.5"
    );
    assert_eq!(restored["document"]["items"][0]["token"], "custom-tok-1");
    assert_eq!(
        restored["document"]["items"][1]["msg"],
        "repeat ops@example.com"
    );
    assert_eq!(restored["replacements"], 7);

    // Opting out of include_map omits matched values.
    let no_map = redact_json(json!({
        "document": {"password": "hidden-value"},
        "keys": ["password"],
        "include_map": false,
    }))
    .expect("include_map: false must succeed");
    assert_eq!(no_map["map"], json!({}));
    assert!(!serde_json::to_string(&no_map)
        .unwrap()
        .contains("hidden-value"));
}

#[test]
fn redact_json_supports_drop_line_and_keyed_hash_and_require_clean() {
    let dropped = redact_json(json!({
        "document": {
            "log": "keep me\ndrop ops@example.com\nkeep too\n",
            "secret": "line1\nline2",
            "pin": 1234
        },
        "keys": ["secret", "pin"],
        "mode": "drop-line",
        "require_clean": true,
    }))
    .expect("redact.json drop-line must succeed");
    assert_eq!(dropped["document"]["log"], "keep me\nkeep too\n");
    assert_eq!(dropped["document"]["secret"], "");
    assert_eq!(dropped["document"]["pin"], Value::Null);
    assert_eq!(dropped["dropped_lines"], 4);
    assert_eq!(dropped["map"], json!({}));

    let hashed = redact_json(json!({
        "document": {"user": "ops@example.com", "pw": "topsecret"},
        "keys": ["pw"],
        "mode": "keyed-hash",
        "hash_key": "json-key",
        "require_clean": true,
    }))
    .expect("redact.json keyed-hash must succeed");
    assert!(hashed["document"]["user"]
        .as_str()
        .unwrap()
        .starts_with("<email:h:"));
    assert!(hashed["document"]["pw"]
        .as_str()
        .unwrap()
        .starts_with("<literal:h:"));

    // require_clean refuses surviving literals inside JSON strings without echoing them.
    let err = redact_json(json!({
        "document": {"note": "value literal-1"},
        "literals": ["literal-1"],
        "require_clean": true,
    }))
    .expect_err("surviving literal in JSON must fail require_clean");
    assert_eq!(err.code, "not_clean");
    assert!(!err.message.contains("literal-1"));

    // Invalid pointer fails closed.
    assert!(redact_json(json!({
        "document": {"a": 1},
        "pointers": ["no-leading-slash"],
    }))
    .is_err());
    assert!(redact_json(json!({
        "document": {"a": 1},
        "pointers": ["/bad~2escape"],
    }))
    .is_err());
}

#[test]
fn redact_restore_is_single_pass_and_longest_match_first() {
    // Value of <email-1> contains <email-2>; single-pass must not re-expand it.
    let output = redact_restore(json!({
        "text": "<email-1> and <email-2> and <token-10> vs <token-1>",
        "map": {
            "<email-1>": "literally <email-2>",
            "<email-2>": "bob@example.com",
            "<token-1>": "short",
            "<token-10>": "long"
        }
    }))
    .expect("restore must succeed");
    assert_eq!(
        output["text"],
        "literally <email-2> and bob@example.com and long vs short"
    );
    assert_eq!(output["replacements"], 4);

    // Argument validation.
    assert!(redact_restore(json!({"map": {}})).is_err());
    assert!(redact_restore(json!({"text": "a", "document": {}, "map": {}})).is_err());
    assert!(redact_restore(json!({"text": "a", "map": {"k": 1}})).is_err());
    assert!(redact_restore(json!({"text": "a", "map": "nope"})).is_err());
}

#[test]
fn golden_log_corpus_scrubs_all_secrets_and_round_trips() {
    let (log, literals, planted) = golden_log_corpus();

    // Mask mode: no planted secret survives, require_clean passes, restore round-trips.
    let masked = redact(json!({
        "text": log,
        "literals": literals,
        "mode": "mask",
        "include_map": true,
        "require_clean": true,
    }))
    .expect("golden corpus mask must pass require_clean");
    let masked_text = masked["text"].as_str().unwrap();
    for secret in &planted {
        assert!(
            !masked_text.contains(secret),
            "mask leaked secret {secret:?}"
        );
    }
    assert!(masked["counts"]["token"].as_u64().unwrap() >= 5);
    assert_eq!(masked["counts"]["url_credential"], 1);
    assert_eq!(masked["counts"]["pem_key"], 1);
    assert_eq!(masked["counts"]["email"], 2);
    assert_eq!(masked["counts"]["ipv4"], 1);
    assert_eq!(masked["counts"]["ipv6"], 1);
    assert_eq!(masked["counts"]["mac"], 1);
    assert_eq!(masked["counts"]["literal"], 2);

    let restored = redact_restore(json!({
        "text": masked_text,
        "map": masked["map"],
    }))
    .expect("golden corpus restore must succeed");
    assert_eq!(restored["text"], log);

    // Default mask call never leaks any planted secret anywhere in the JSON response.
    let hidden = redact(json!({
        "text": log,
        "literals": literals,
        "require_clean": true,
    }))
    .expect("default golden corpus mask must pass");
    let hidden_json = serde_json::to_string(&hidden).unwrap();
    for secret in &planted {
        assert!(
            !hidden_json.contains(secret),
            "default redact.text response leaked {secret:?}"
        );
    }

    // Drop-line mode: only clean start/shutdown lines remain.
    let dropped = redact(json!({
        "text": log,
        "literals": literals,
        "mode": "drop-line",
        "require_clean": true,
    }))
    .expect("golden corpus drop-line must pass require_clean");
    let dropped_text = dropped["text"].as_str().unwrap();
    assert_eq!(
        dropped_text,
        concat!(
            "2026-10-18T10:00:01Z INFO service starting host=edge\n",
            "2026-10-18T10:00:09Z INFO shutdown complete\n"
        )
    );
    for secret in &planted {
        assert!(
            !dropped_text.contains(secret),
            "drop-line leaked secret {secret:?}"
        );
    }

    // Keyed-hash mode: no planted secret survives, require_clean passes, restore round-trips.
    let hashed = redact(json!({
        "text": log,
        "literals": literals,
        "mode": "keyed-hash",
        "hash_key": "corpus-hmac-key",
        "include_map": true,
        "require_clean": true,
    }))
    .expect("golden corpus keyed-hash must pass require_clean");
    let hashed_text = hashed["text"].as_str().unwrap();
    for secret in &planted {
        assert!(
            !hashed_text.contains(secret),
            "keyed-hash leaked secret {secret:?}"
        );
    }
    let hashed_restored = redact_restore(json!({
        "text": hashed_text,
        "map": hashed["map"],
    }))
    .expect("golden corpus keyed-hash restore must succeed");
    assert_eq!(hashed_restored["text"], log);
}

#[test]
fn large_input_bounded_performance_sanity_check() {
    // 10 MB realistic log with periodic secrets across all three modes.
    const TARGET_BYTES: usize = 10 << 20;
    let clean_line = "2026-10-18T12:00:00Z INFO worker heartbeat ok status=healthy latency_ms=12\n";
    let secret_line = concat!(
        "2026-10-18T12:00:01Z WARN mail ops@example.com from 198.51.100.9 tok gh",
        "p_0123456789abcdef0123\n"
    );
    let block = format!("{}{}", clean_line.repeat(64), secret_line);
    let reps = TARGET_BYTES / block.len();
    let input = block.repeat(reps);
    assert!(input.len() >= TARGET_BYTES - block.len());

    let started = Instant::now();
    let masked = redact_text_with_options(
        &input,
        &RedactOptions {
            literals: &[],
            mode: Mode::Mask,
            hash_key: None,
        },
        false,
    )
    .expect("10 MB mask must succeed");
    assert_eq!(masked.counts.email, reps);
    assert_eq!(masked.counts.ipv4, reps);
    assert_eq!(masked.counts.token, reps);
    assert!(!masked.text.contains("ops@example.com"));

    let dropped = redact_text_with_options(
        &input,
        &RedactOptions {
            literals: &[],
            mode: Mode::DropLine,
            hash_key: None,
        },
        false,
    )
    .expect("10 MB drop-line must succeed");
    assert_eq!(dropped.dropped_lines, reps);
    assert!(!dropped.text.contains("198.51.100.9"));

    let hashed = redact_text_with_options(
        &input,
        &RedactOptions {
            literals: &[],
            mode: Mode::KeyedHash,
            hash_key: Some("perf-key"),
        },
        false,
    )
    .expect("10 MB keyed-hash must succeed");
    assert_eq!(hashed.counts.token, reps);
    assert!(hashed.text.contains("<token:h:"));

    assert!(
        started.elapsed() < Duration::from_secs(30),
        "10 MB redaction across all 3 modes took {:?}",
        started.elapsed()
    );
}
