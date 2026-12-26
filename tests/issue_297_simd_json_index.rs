//! Issue #297: simdjson stage-1 SIMD/SWAR structural JSON indexer and indexed
//! pointer navigation parity tests.
//!
//! Covers:
//! 1. Direct per-ISA parity of `json_classify_block64`, `prefix_xor`,
//!    `json_escaped_mask`, and `json_build_structural_index` across SWAR, SSE2,
//!    AVX2, NEON, and RVV hooks at every byte value and 64-byte block boundary.
//! 2. End-to-end parity of `json.get` and `json.has` across stdin, `args.text`,
//!    and bound `args.document` paths for payloads above the stage-1 indexing
//!    threshold (escapes, surrogate pairs, backslash runs straddling 64-byte
//!    boundaries, UTF-8, edge numbers, duplicate keys in skipped branches,
//!    depth/size limits, BOM, trailing input, and error ordering).

#[allow(dead_code)]
#[path = "../src/bytes/mod.rs"]
mod bytes;

use bytes::{isa_hooks, JsonStructuralMasks};
use flow::applets::{self, AppletError, ExecutionBudgetExceeded, ExecutionContext};
use serde_json::{json, Map, Value};
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

const MAX_DEPTH: usize = 128;
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;

fn ref_classify_block64(input: &[u8]) -> JsonStructuralMasks {
    let mut out = JsonStructuralMasks::default();
    for (i, &b) in input.iter().enumerate() {
        let bit = 1u64 << i;
        match b {
            b'"' => out.quote |= bit,
            b'\\' => out.backslash |= bit,
            b'{' | b'}' | b'[' | b']' | b':' | b',' => out.op |= bit,
            b' ' | b'\t' | b'\n' | b'\r' => out.whitespace |= bit,
            _ => {}
        }
    }
    out
}

fn ref_escaped_mask(backslash: u64, prev_escaped: u64) -> (u64, u64) {
    let mut escaped = 0u64;
    let mut is_esc = prev_escaped & 1;
    for i in 0..64 {
        if is_esc != 0 {
            escaped |= 1u64 << i;
            is_esc = 0;
        } else if ((backslash >> i) & 1) != 0 {
            is_esc = 1;
        }
    }
    (escaped, is_esc)
}

fn ref_structural_index(input: &[u8]) -> (Vec<u32>, bool) {
    let mut out = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut prev_ws_or_op = true;
    for (i, &b) in input.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            prev_ws_or_op = false;
            continue;
        }
        let is_op = matches!(b, b'{' | b'}' | b'[' | b']' | b':' | b',');
        let is_ws = matches!(b, b' ' | b'\t' | b'\n' | b'\r');
        if b == b'"' {
            out.push(i as u32);
            in_string = true;
            prev_ws_or_op = false;
        } else if is_op {
            out.push(i as u32);
            prev_ws_or_op = true;
        } else if is_ws {
            prev_ws_or_op = true;
        } else {
            if prev_ws_or_op {
                out.push(i as u32);
            }
            prev_ws_or_op = false;
        }
    }
    (out, in_string)
}

fn run_raw(name: &str, args: Value, input: &[u8]) -> Result<Value, AppletError> {
    let args: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    applets::execute(name, &args, input)
}

fn run_with_context(
    name: &str,
    args: Value,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let args: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    applets::execute_with_context(name, &args, input, Path::new("."), context)
}

fn outcome(result: Result<Value, AppletError>) -> Result<Value, (String, String)> {
    result.map_err(|error| (error.code.to_owned(), error.message))
}

#[test]
fn classify_block64_matches_reference_across_all_bytes_and_isas() {
    // Every byte value 0..=255 split into 4 contiguous 64-byte blocks.
    let all_bytes: Vec<u8> = (0..=255u8).collect();
    for chunk in all_bytes.chunks(64) {
        let block: &[u8; 64] = chunk.try_into().unwrap();
        let expected = ref_classify_block64(block);
        assert_eq!(bytes::json_classify_block64(block), expected);
        assert_eq!(isa_hooks::json_classify_block64_swar(block), expected);
        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(isa_hooks::json_classify_block64_sse2(block), expected);
            if let Some(avx2) = isa_hooks::json_classify_block64_avx2(block) {
                assert_eq!(avx2, expected);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            assert_eq!(isa_hooks::json_classify_block64_neon(block), expected);
        }
        #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
        {
            if bytes::riscv_has_vector_extension() {
                assert_eq!(isa_hooks::json_classify_block64_rvv(block), expected);
            }
        }
    }

    // Partial block lengths 0..=64 for SWAR and dispatch.
    for len in 0..=64 {
        let slice: Vec<u8> = (0..len).map(|i| ((i * 13) & 0xff) as u8).collect();
        let expected = ref_classify_block64(&slice);
        assert_eq!(bytes::json_classify_block64(&slice), expected);
        assert_eq!(isa_hooks::json_classify_block64_swar(&slice), expected);
    }

    // Deterministic randomized blocks exercising adjacent specials and non-ASCII.
    let mut state = 0x517c_c1b7_2722_0a95u64;
    let alphabet = [
        b'"', b'\\', b'{', b'}', b'[', b']', b':', b',', b' ', b'\t', b'\n', b'\r', b'a', b'0',
        0x00, 0x0b, 0x0c, 0x1f, 0x29, 0x2b, 0x2d, 0x3b, 0x59, 0x5f, 0x79, 0x7c, 0x7f, 0x80, 0xc3,
        0xff,
    ];
    for _ in 0..256 {
        let mut block = [0u8; 64];
        for slot in &mut block {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *slot = alphabet[(state as usize) % alphabet.len()];
        }
        let expected = ref_classify_block64(&block);
        assert_eq!(bytes::json_classify_block64(&block), expected);
        assert_eq!(isa_hooks::json_classify_block64_swar(&block), expected);
        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(isa_hooks::json_classify_block64_sse2(&block), expected);
            if let Some(avx2) = isa_hooks::json_classify_block64_avx2(&block) {
                assert_eq!(avx2, expected);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            assert_eq!(isa_hooks::json_classify_block64_neon(&block), expected);
        }
    }
}

#[test]
fn escaped_mask_and_prefix_xor_match_reference_across_edge_patterns() {
    let patterns = [
        0u64,
        1,
        0b11,
        0b111,
        0b1111,
        1 << 62,
        1 << 63,
        0b11 << 62,
        0b111 << 61,
        u64::MAX,
        u64::MAX << 1,
        u64::MAX >> 1,
        0x5555_5555_5555_5555,
        0xAAAA_AAAA_AAAA_AAAA,
        0x8000_0000_0000_0001,
        0x0001_0000_0000_0000,
    ];
    for &prev in &[0u64, 1u64] {
        for &mask in &patterns {
            assert_eq!(
                bytes::json_escaped_mask(mask, prev),
                ref_escaped_mask(mask, prev),
                "mask={mask:#018x} prev={prev}"
            );
        }
    }

    let mut state = 0xdead_beef_cafe_babeu64;
    for _ in 0..2000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let prev = state & 1;
        assert_eq!(
            bytes::json_escaped_mask(state, prev),
            ref_escaped_mask(state, prev)
        );
    }

    // Verify prefix_xor on empty, single, paired, and full masks.
    assert_eq!(bytes::prefix_xor(0), 0);
    assert_eq!(bytes::prefix_xor(1), u64::MAX);
    assert_eq!(bytes::prefix_xor(0b11), 0b01);
    assert_eq!(bytes::prefix_xor(0b10010), 0b01110);
    assert_eq!(bytes::prefix_xor(1 << 63), 1 << 63);
}

#[test]
fn structural_index_matches_reference_across_64_byte_boundaries() {
    let mut inputs: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        b"   \n\t\r  ".to_vec(),
        b"null".to_vec(),
        b"\"\"".to_vec(),
        b"\"\\\"".to_vec(),
        b"\"\\\\\"".to_vec(),
        b"\"\\\\\\\"".to_vec(),
        b"\"unclosed".to_vec(),
        b"\"unclosed\\".to_vec(),
        br#"{"a":1,"b":"hi\"there\\","c":[true,false,null,-42.5e+2]}"#.to_vec(),
    ];

    // Place single, double, triple, 63-byte, 64-byte, and 65-byte backslash runs
    // immediately before a quote straddling the 64-byte block boundary.
    for bs_len in [1usize, 2, 3, 62, 63, 64, 65] {
        let mut s = Vec::with_capacity(140);
        s.extend_from_slice(br#"{"k":""#);
        let pad_len = 64usize.saturating_sub(s.len()).saturating_sub(bs_len);
        s.resize(s.len() + pad_len, b'x');
        s.resize(s.len() + bs_len, b'\\');
        s.push(b'"');
        if bs_len % 2 == 1 {
            // Escaped quote; close string later in block 1.
            s.extend_from_slice(b"tail\"");
        }
        s.extend_from_slice(br#","n":123}"#);
        inputs.push(s);
    }

    // Shift a rich JSON object across every offset 0..=66 to hit every boundary.
    let body = r#"{"a":"x\"y\\z","u":"café😀日本語","nums":[0,1,-2,3.14],"flag":true}"#.as_bytes();
    for pad in 0..=66 {
        let mut s = vec![b' '; pad];
        s.extend_from_slice(body);
        inputs.push(s);
    }

    for raw in &inputs {
        let (expected, expected_unclosed) = ref_structural_index(raw);
        let mut got = Vec::new();
        let unclosed = bytes::json_build_structural_index(raw, &mut got);
        assert_eq!(unclosed, expected_unclosed, "unclosed len={}", raw.len());
        assert_eq!(got, expected, "dispatch index len={}", raw.len());

        let mut got_swar = Vec::new();
        let unclosed_swar = isa_hooks::json_build_structural_index_swar(raw, &mut got_swar);
        assert_eq!(unclosed_swar, expected_unclosed);
        assert_eq!(got_swar, expected, "swar index len={}", raw.len());
    }
}

#[test]
fn indexed_json_get_and_has_match_document_path_above_threshold() {
    let mut raw = Vec::new();
    raw.extend_from_slice(br#"{"items":["#);
    for i in 0..1500usize {
        if i > 0 {
            raw.push(b',');
        }
        let _ = write!(
            raw,
            r#"{{"id":{i},"name":"item-{i}","note":"line\nquote\"slash\\\/hex\u0041\u0007\uD83D\uDE00","utf8":"雪café😀"}}"#
        );
    }
    raw.extend_from_slice(
        br#"],"meta":{"slash/key":{"tilde~key":"found-it"},"nums":[0,-0,1e2,1.0,18446744073709551615,-9223372036854775808],"nil":null,"empty_obj":{},"empty_arr":[]}}"#,
    );
    let text = std::str::from_utf8(&raw).expect("valid utf8");
    let doc: Value = serde_json::from_slice(&raw).expect("valid JSON");
    let fallback = json!("fallback");

    for pointer in [
        "",
        "/items/0/id",
        "/items/1499/note",
        "/items/1499/utf8",
        "/meta/slash~1key/tilde~0key",
        "/meta/nums",
        "/meta/nums/1",
        "/meta/nums/2",
        "/meta/nums/3",
        "/meta/nums/4",
        "/meta/nums/5",
        "/meta/nums/01",
        "/meta/nums/-",
        "/meta/nums/999999999999999999999999",
        "/meta/nil",
        "/meta/empty_obj/x",
        "/meta/empty_arr/0",
        "/missing",
        "bad-pointer",
        "/a~2",
    ] {
        for default in [None, Some(fallback.clone())] {
            let mut stdin_args = json!({ "pointer": pointer });
            let mut text_args = json!({ "text": text, "pointer": pointer });
            let mut doc_args = json!({ "document": doc.clone(), "pointer": pointer });
            if let Some(d) = &default {
                stdin_args["default"] = d.clone();
                text_args["default"] = d.clone();
                doc_args["default"] = d.clone();
            }
            let expected = outcome(run_raw("json.get", doc_args, &[]));
            assert_eq!(
                outcome(run_raw("json.get", stdin_args, &raw)),
                expected,
                "get stdin pointer={pointer:?} default={default:?}"
            );
            assert_eq!(
                outcome(run_raw("json.get", text_args, &[])),
                expected,
                "get text pointer={pointer:?} default={default:?}"
            );
        }

        let has_expected = outcome(run_raw(
            "json.has",
            json!({ "document": doc.clone(), "path": pointer }),
            &[],
        ));
        assert_eq!(
            outcome(run_raw("json.has", json!({ "path": pointer }), &raw)),
            has_expected,
            "has stdin path={pointer:?}"
        );
        assert_eq!(
            outcome(run_raw(
                "json.has",
                json!({ "text": text, "path": pointer }),
                &[]
            )),
            has_expected,
            "has text path={pointer:?}"
        );
    }

    // UTF-8 BOM prefix is stripped identically on indexed path.
    let mut with_bom = b"\xef\xbb\xbf".to_vec();
    with_bom.extend_from_slice(&raw);
    assert_eq!(
        outcome(run_raw(
            "json.get",
            json!({ "pointer": "/meta/slash~1key/tilde~0key" }),
            &with_bom
        )),
        Ok(json!("found-it"))
    );
}

#[test]
fn indexed_path_preserves_duplicate_keys_limits_and_error_ordering() {
    let pad = "x".repeat(200);

    // Duplicate key in a skipped branch (small object and >32-key object).
    let dup_small = format!(r#"{{"pad":"{pad}","keep":1,"skip":{{"d":1,"d":2}}}}"#);
    assert!(run_raw(
        "json.get",
        json!({ "pointer": "/keep" }),
        dup_small.as_bytes()
    )
    .unwrap_err()
    .message
    .contains("duplicate key"));

    let mut big_obj = String::from("{");
    for i in 0..40 {
        if i > 0 {
            big_obj.push(',');
        }
        let _ = write!(big_obj, r#""k{i}":{i}"#);
    }
    big_obj.push_str(r#","k5":99}"#);
    let dup_large = format!(r#"{{"pad":"{pad}","keep":1,"skip":{big_obj}}}"#);
    assert!(run_raw(
        "json.get",
        json!({ "pointer": "/keep" }),
        dup_large.as_bytes()
    )
    .unwrap_err()
    .message
    .contains("duplicate key"));
    assert!(
        run_raw("json.has", json!({ "path": "/keep" }), dup_large.as_bytes())
            .unwrap_err()
            .message
            .contains("duplicate key")
    );

    // Parse errors win over malformed pointer arguments.
    let invalid_json = format!(r#"{{"pad":"{pad}","bad":"\uD800"}}"#);
    assert!(run_raw(
        "json.get",
        json!({ "pointer": "no-leading-slash" }),
        invalid_json.as_bytes()
    )
    .unwrap_err()
    .message
    .contains("stdin is not valid JSON"));

    // Trailing input is rejected.
    let trailing = format!(r#"{{"pad":"{pad}","ok":1}} trailing"#);
    assert!(
        run_raw("json.get", json!({ "pointer": "/ok" }), trailing.as_bytes())
            .unwrap_err()
            .message
            .contains("stdin is not valid JSON")
    );

    // Depth / recursion limit boundary matches serde_json.
    let mut deep = vec![b'['; MAX_DEPTH + 1];
    deep.extend(std::iter::repeat_n(b' ', 160));
    deep.push(b'0');
    deep.extend(std::iter::repeat_n(b']', MAX_DEPTH + 1));
    assert!(run_raw("json.get", json!({ "pointer": "" }), &deep)
        .unwrap_err()
        .message
        .contains("recursion limit"));

    // Byte size limit is enforced.
    let oversized = format!(r#"{{"keep":1,"big":"{}"}}"#, "a".repeat(MAX_JSON_BYTES));
    assert!(run_raw(
        "json.get",
        json!({ "pointer": "/keep" }),
        oversized.as_bytes()
    )
    .unwrap_err()
    .message
    .contains(&format!("{MAX_JSON_BYTES}-byte limit")));

    // Cancellation is honored.
    let valid = format!(r#"{{"pad":"{pad}","ok":1}}"#);
    let cancelled = ExecutionContext::new(&|| Err(ExecutionBudgetExceeded::Cancelled));
    assert!(run_with_context(
        "json.get",
        json!({ "pointer": "/ok" }),
        valid.as_bytes(),
        &cancelled
    )
    .is_err());
}
