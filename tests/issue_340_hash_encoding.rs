//! Regression tests for issue #340: HMAC-SHA256, streaming file digests,
//! raw-bytes base64/hex decoding, and manifest contract consistency.
use flow::applets::{
    execute_in_cwd, execute_with_context, AppletErrorKind, ExecutionBudgetExceeded,
    ExecutionContext,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn call(
    op: &str,
    value: Value,
    input: &[u8],
    cwd: &Path,
) -> Result<Value, flow::applets::AppletError> {
    execute_in_cwd(op, &args(value), input, cwd)
}

#[test]
fn hmac_sha256_matches_rfc4231_and_validates_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let dd50 = [0xddu8; 50];
    let cd50 = [0xcdu8; 50];
    let vectors = [
        (
            json!({"key_hex": "0b".repeat(20)}),
            b"Hi There".as_slice(),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            json!({"key": "Jefe", "text": "what do ya want for nothing?"}),
            b"".as_slice(),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ),
        (
            json!({"key_hex": "aa".repeat(20)}),
            dd50.as_slice(),
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe",
        ),
        (
            json!({"key_hex": "0102030405060708090a0b0c0d0e0f10111213141516171819"}),
            cd50.as_slice(),
            "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b",
        ),
        (
            json!({"key_hex": "aa".repeat(131), "text": "Test Using Larger Than Block-Size Key - Hash Key First"}),
            b"".as_slice(),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ),
        (
            json!({"key_hex": "aa".repeat(131), "text": "This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm."}),
            b"".as_slice(),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2",
        ),
        (
            json!({"key": "", "text": ""}),
            b"".as_slice(),
            "b613679a0814d9ec772f95d778c35fc5ff1697c493715653c6c712144292c5ad",
        ),
    ];

    for (arguments, stdin, expected) in vectors {
        assert_eq!(
            call("hash.hmac_sha256", arguments, stdin, dir.path()).unwrap(),
            Value::String(expected.into())
        );
    }

    for invalid in [
        json!({"text": "abc"}),
        json!({"key": "a", "key_hex": "61", "text": "abc"}),
        json!({"key_hex": "zz", "text": "abc"}),
        json!({"key_hex": "0", "text": "abc"}),
        json!({"key": 123, "text": "abc"}),
        json!({"key_hex": true, "text": "abc"}),
        json!({"key": "a", "text": "abc", "path": "file.bin"}),
    ] {
        let error = call("hash.hmac_sha256", invalid, b"", dir.path()).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(error.kind, AppletErrorKind::Permanent);
    }
}

#[test]
fn streaming_file_digests_match_in_memory_and_honor_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let filename = "payload.bin";
    let filepath = dir.path().join(filename);
    let block: Vec<u8> = (0..65536).map(|i| ((i * 37 + 13) & 0xff) as u8).collect();
    let repeats = 36usize; // 2.25 MiB (36 chunks of 64 KiB)
    let mut full = Vec::with_capacity(block.len() * repeats);
    let mut file = File::create(&filepath).unwrap();
    for _ in 0..repeats {
        file.write_all(&block).unwrap();
        full.extend_from_slice(&block);
    }
    file.flush().unwrap();
    drop(file);

    let sha256_mem = call("hash.sha256", json!({}), &full, dir.path()).unwrap();
    let sha256_file = call("hash.sha256", json!({"path": filename}), b"", dir.path()).unwrap();
    assert_eq!(sha256_file, sha256_mem);

    let sha512_mem = call("hash.sha512", json!({}), &full, dir.path()).unwrap();
    let sha512_file = call("hash.sha512", json!({"path": filepath}), b"", dir.path()).unwrap();
    assert_eq!(sha512_file, sha512_mem);

    let hmac_mem = call(
        "hash.hmac_sha256",
        json!({"key": "streaming-secret"}),
        &full,
        dir.path(),
    )
    .unwrap();
    let hmac_file = call(
        "hash.hmac_sha256",
        json!({"key": "streaming-secret", "path": filename}),
        b"",
        dir.path(),
    )
    .unwrap();
    assert_eq!(hmac_file, hmac_mem);

    // Reject mutual exclusion of text and path.
    for op in ["hash.sha256", "hash.sha512"] {
        let error = call(
            op,
            json!({"text": "abc", "path": filename}),
            b"",
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
    }

    // Reject non-regular files (directories).
    let subdir = dir.path().join("subdir");
    fs::create_dir(&subdir).unwrap();
    for (op, params) in [
        ("hash.sha256", json!({"path": subdir})),
        ("hash.sha512", json!({"path": subdir})),
        ("hash.hmac_sha256", json!({"key": "k", "path": subdir})),
    ] {
        let error = call(op, params, b"", dir.path()).unwrap_err();
        assert_eq!(error.code, "invalid_request");
    }

    // Cancellation stops streaming mid-file.
    let polls = AtomicUsize::new(0);
    let cancel = || {
        if polls.fetch_add(1, Ordering::Relaxed) + 1 >= 6 {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let error = execute_with_context(
        "hash.sha256",
        &args(json!({"path": filename})),
        b"",
        dir.path(),
        &ExecutionContext::new(&cancel),
    )
    .unwrap_err();
    assert_eq!(error.code, "cancelled");
    assert_eq!(error.kind, AppletErrorKind::Cancelled);
    assert!(polls.load(Ordering::Relaxed) < 20);
}

#[cfg(unix)]
#[test]
fn streaming_file_digest_refuses_fifo_without_blocking() {
    use std::process::Command;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe.fifo");
    let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success(), "mkfifo failed: {status}");

    let budget = || Ok(());
    let context = ExecutionContext::new(&budget).with_fs_timeout(Some(Duration::from_millis(50)));
    let error = execute_with_context(
        "hash.sha256",
        &args(json!({"path": fifo})),
        b"",
        dir.path(),
        &context,
    )
    .unwrap_err();
    assert_eq!(error.kind, AppletErrorKind::Timeout);
}

#[test]
fn decode_base64_and_hex_support_raw_bytes_and_preserve_utf8_default() {
    let dir = tempfile::tempdir().unwrap();
    let raw = vec![0x00u8, 0x01, 0x7f, 0x80, 0xfe, 0xff];
    let raw_json = Value::Array(raw.iter().map(|&b| Value::from(b)).collect());

    assert_eq!(
        call(
            "decode.hex",
            json!({"text": "00017f80feff", "output_encoding": "bytes"}),
            b"",
            dir.path(),
        )
        .unwrap(),
        raw_json
    );
    assert_eq!(
        call(
            "decode.base64",
            json!({"text": "AAF/gP7/", "output_encoding": "bytes"}),
            b"",
            dir.path(),
        )
        .unwrap(),
        raw_json
    );
    assert_eq!(
        call(
            "decode.base64",
            json!({
                "text": "AAF_gP7_",
                "url_safe": true,
                "padding": false,
                "output_encoding": "hex",
            }),
            b"",
            dir.path(),
        )
        .unwrap(),
        json!("00017f80feff")
    );
    assert_eq!(
        call(
            "decode.hex",
            json!({"text": "00017F80FEFF", "output_encoding": "base64"}),
            b"",
            dir.path(),
        )
        .unwrap(),
        json!("AAF/gP7/")
    );
    assert_eq!(
        call(
            "decode.hex",
            json!({"text": "666f6f", "output_encoding": "utf8"}),
            b"",
            dir.path(),
        )
        .unwrap(),
        json!("foo")
    );
    assert_eq!(
        call("decode.hex", json!({"text": "666f6f"}), b"", dir.path()).unwrap(),
        json!("foo")
    );

    // Default UTF-8 validation remains strict for invalid UTF-8 bytes.
    assert!(call("decode.hex", json!({"text": "ff"}), b"", dir.path()).is_err());
    assert!(call("decode.base64", json!({"text": "/w=="}), b"", dir.path()).is_err());

    // Invalid output_encoding values and wrong types are rejected.
    for bad in [json!("latin1"), json!(true), json!(null), json!(42)] {
        let e1 = call(
            "decode.hex",
            json!({"text": "666f6f", "output_encoding": bad.clone()}),
            b"",
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(e1.code, "invalid_request");
        let e2 = call(
            "decode.base64",
            json!({"text": "Zm9v", "output_encoding": bad}),
            b"",
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(e2.code, "invalid_request");
    }
}

#[test]
fn hash_and_decode_manifests_have_consistent_ports_and_parameters() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let expected = [
        ("core.hash_sha256.json", "hash.sha256", true),
        ("core.hash_sha512.json", "hash.sha512", true),
        ("core.hash_hmac_sha256.json", "hash.hmac_sha256", true),
        ("core.decode_base64.json", "decode.base64", false),
        ("core.decode_hex.json", "decode.hex", false),
    ];

    for (filename, name, accepts_stdin) in expected {
        let path = manifest_dir.join(filename);
        let raw = fs::read_to_string(&path).unwrap();
        let manifest: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(manifest["name"], name, "{filename}");
        assert_eq!(manifest["accepts_stdin"], accepts_stdin, "{filename}");

        let params: BTreeSet<&str> = manifest["parameters"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut port_inputs: BTreeSet<&str> = manifest["contract"]["ports"]["inputs"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        if accepts_stdin {
            assert!(port_inputs.remove("stdin"), "{filename} missing stdin port");
        }
        assert_eq!(params, port_inputs, "{filename} parameter/port mismatch");
        assert!(
            manifest["contract"]["ports"]["outputs"]["value"].is_object(),
            "{filename} missing value output port"
        );
    }
}
