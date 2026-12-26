//! Parity tests and throughput microbenchmark for the multi-ISA byte kernels
//! in `src/bytes/mod.rs` (issue #296).

#[allow(dead_code)]
#[path = "../src/bytes/mod.rs"]
mod bytes;

use bytes::isa_hooks;
use serde_json::{json, Value};

fn ref_json_escape(input: &[u8]) -> Option<usize> {
    input
        .iter()
        .position(|&byte| byte < 0x20 || byte == b'"' || byte == b'\\')
}

fn ref_csv_special(input: &[u8], delim: u8) -> Option<usize> {
    input
        .iter()
        .position(|&byte| byte == delim || byte == b'"' || byte == b'\n' || byte == b'\r')
}

fn ref_is_ascii(input: &[u8]) -> bool {
    input.iter().all(|&byte| byte < 0x80)
}

fn ref_json_escape_extra(input: &[u8]) -> usize {
    input
        .iter()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 1,
            0x00..=0x1f => 5,
            _ => 0,
        })
        .sum()
}

fn next_random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn assert_all_json_escape_paths(input: &[u8], label: &str) {
    let expected = ref_json_escape(input);
    assert_eq!(bytes::find_json_escape(input), expected, "dispatch {label}");
    assert_eq!(
        isa_hooks::find_json_escape_swar(input),
        expected,
        "swar {label}"
    );
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(
            isa_hooks::find_json_escape_sse2(input),
            expected,
            "sse2 {label}"
        );
        if let Some(actual) = isa_hooks::find_json_escape_avx2(input) {
            assert_eq!(actual, expected, "avx2 {label}");
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        assert_eq!(
            isa_hooks::find_json_escape_neon(input),
            expected,
            "neon {label}"
        );
    }
}

fn assert_all_csv_special_paths(input: &[u8], delim: u8, label: &str) {
    let expected = ref_csv_special(input, delim);
    assert_eq!(
        bytes::find_csv_special(input, delim),
        expected,
        "dispatch {label}"
    );
    assert_eq!(
        isa_hooks::find_csv_special_swar(input, delim),
        expected,
        "swar {label}"
    );
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(
            isa_hooks::find_csv_special_sse2(input, delim),
            expected,
            "sse2 {label}"
        );
        if let Some(actual) = isa_hooks::find_csv_special_avx2(input, delim) {
            assert_eq!(actual, expected, "avx2 {label}");
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        assert_eq!(
            isa_hooks::find_csv_special_neon(input, delim),
            expected,
            "neon {label}"
        );
    }
}

fn assert_all_is_ascii_paths(input: &[u8], label: &str) {
    let expected = ref_is_ascii(input);
    assert_eq!(bytes::is_ascii_fast(input), expected, "dispatch {label}");
    assert_eq!(
        isa_hooks::is_ascii_fast_swar(input),
        expected,
        "swar {label}"
    );
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(
            isa_hooks::is_ascii_fast_sse2(input),
            expected,
            "sse2 {label}"
        );
        if let Some(actual) = isa_hooks::is_ascii_fast_avx2(input) {
            assert_eq!(actual, expected, "avx2 {label}");
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        assert_eq!(
            isa_hooks::is_ascii_fast_neon(input),
            expected,
            "neon {label}"
        );
    }
}

fn assert_all_case_paths(input: &[u8], label: &str) {
    let mut expected_lower = input.to_vec();
    expected_lower.make_ascii_lowercase();
    let mut expected_upper = input.to_vec();
    expected_upper.make_ascii_uppercase();

    let mut buf = input.to_vec();
    bytes::to_ascii_lower_bytes(&mut buf);
    assert_eq!(buf, expected_lower, "dispatch lower {label}");

    buf.copy_from_slice(input);
    bytes::to_ascii_upper_bytes(&mut buf);
    assert_eq!(buf, expected_upper, "dispatch upper {label}");

    buf.copy_from_slice(input);
    isa_hooks::to_ascii_lower_swar(&mut buf);
    assert_eq!(buf, expected_lower, "swar lower {label}");

    buf.copy_from_slice(input);
    isa_hooks::to_ascii_upper_swar(&mut buf);
    assert_eq!(buf, expected_upper, "swar upper {label}");

    #[cfg(target_arch = "x86_64")]
    {
        buf.copy_from_slice(input);
        isa_hooks::to_ascii_lower_sse2(&mut buf);
        assert_eq!(buf, expected_lower, "sse2 lower {label}");

        buf.copy_from_slice(input);
        isa_hooks::to_ascii_upper_sse2(&mut buf);
        assert_eq!(buf, expected_upper, "sse2 upper {label}");

        buf.copy_from_slice(input);
        if isa_hooks::to_ascii_lower_avx2(&mut buf) {
            assert_eq!(buf, expected_lower, "avx2 lower {label}");
        }

        buf.copy_from_slice(input);
        if isa_hooks::to_ascii_upper_avx2(&mut buf) {
            assert_eq!(buf, expected_upper, "avx2 upper {label}");
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        buf.copy_from_slice(input);
        isa_hooks::to_ascii_lower_neon(&mut buf);
        assert_eq!(buf, expected_lower, "neon lower {label}");

        buf.copy_from_slice(input);
        isa_hooks::to_ascii_upper_neon(&mut buf);
        assert_eq!(buf, expected_upper, "neon upper {label}");
    }
}

fn assert_all_escape_extra_paths(input: &[u8], label: &str) {
    let expected = ref_json_escape_extra(input);
    assert_eq!(
        bytes::json_escape_extra(input),
        expected,
        "dispatch {label}"
    );
    assert_eq!(
        isa_hooks::json_escape_extra_scalar(input),
        expected,
        "scalar {label}"
    );
    if let Some(actual) = bytes::json_escape_extra_vector(input) {
        assert_eq!(actual, expected, "vector {label}");
    }
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(
            isa_hooks::json_escape_extra_sse2(input),
            expected,
            "sse2 {label}"
        );
        if let Some(actual) = isa_hooks::json_escape_extra_avx2(input) {
            assert_eq!(actual, expected, "avx2 {label}");
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        assert_eq!(
            isa_hooks::json_escape_extra_neon(input),
            expected,
            "neon {label}"
        );
    }
}

#[test]
fn active_isa_reports_expected_kernel_name() {
    let isa = bytes::active_isa();
    #[cfg(target_arch = "x86_64")]
    assert!(
        matches!(isa, "avx2" | "sse2"),
        "unexpected x86_64 isa: {isa}"
    );
    #[cfg(target_arch = "aarch64")]
    assert_eq!(isa, "neon");
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    assert_eq!(isa, "swar");
}

#[test]
fn find_json_escape_parity_all_alignments_and_byte_values() {
    let mut backing = vec![b'a'; 256];
    for offset in 0..128 {
        for len in [0, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 96, 128] {
            let slice = &backing[offset..offset + len];
            assert_all_json_escape_paths(slice, &format!("clean off={offset} len={len}"));
        }
    }

    for byte in 0..=255u8 {
        for offset in 0..128 {
            let len = 97;
            let pos = byte as usize % len;
            backing[offset..offset + len].fill(b'x');
            backing[offset + pos] = byte;
            let label = format!("byte=0x{byte:02x} off={offset} pos={pos}");
            assert_all_json_escape_paths(&backing[offset..offset + len], &label);
        }
    }

    // Boundary offsets around 8, 16, 32, and 64 byte lanes.
    let mut state = 0x1234_5678_9abc_def0u64;
    for len in [0, 1, 7, 8, 15, 16, 31, 32, 63, 64, 65, 127, 128, 129] {
        let data: Vec<u8> = (0..len + 128)
            .map(|_| (next_random(&mut state) >> 8) as u8)
            .collect();
        for offset in 0..128 {
            assert_all_json_escape_paths(
                &data[offset..offset + len],
                &format!("rand off={offset} len={len}"),
            );
        }
    }
}

#[test]
fn find_csv_special_parity_all_alignments_and_delimiters() {
    let delims = [
        b',', b'\t', b';', b'|', b'"', b'\n', b'\r', 0x00, 0x7f, 0x80, 0xff,
    ];
    let mut backing = vec![b'z'; 256];
    for delim in delims {
        for offset in 0..128 {
            for len in [0, 1, 7, 8, 15, 16, 31, 32, 33, 63, 64, 65, 128] {
                let slice = &backing[offset..offset + len];
                assert_all_csv_special_paths(
                    slice,
                    delim,
                    &format!("clean delim=0x{delim:02x} off={offset} len={len}"),
                );
            }
            let len = 97;
            for target in [delim, b'"', b'\n', b'\r', 0x1f, 0x20, 0x80, 0xff] {
                for pos in [0, 7, 8, 15, 16, 31, 32, 63, 64, 96] {
                    backing[offset..offset + len].fill(b'a');
                    backing[offset + pos] = target;
                    assert_all_csv_special_paths(
                        &backing[offset..offset + len],
                        delim,
                        &format!(
                            "delim=0x{delim:02x} target=0x{target:02x} off={offset} pos={pos}"
                        ),
                    );
                }
            }
        }
    }
}

#[test]
fn is_ascii_fast_parity_all_alignments_and_boundaries() {
    let mut backing = vec![0x7fu8; 256];
    for offset in 0..128 {
        for len in [0, 1, 7, 8, 15, 16, 31, 32, 33, 63, 64, 65, 128] {
            assert_all_is_ascii_paths(
                &backing[offset..offset + len],
                &format!("ascii off={offset} len={len}"),
            );
        }
        let len = 97;
        for pos in [0, 7, 8, 15, 16, 31, 32, 63, 64, 95, 96] {
            for non_ascii in [0x80u8, 0xc3, 0xe2, 0xf0, 0xff] {
                backing[offset..offset + len].fill(b'A');
                backing[offset + pos] = non_ascii;
                assert_all_is_ascii_paths(
                    &backing[offset..offset + len],
                    &format!("non_ascii=0x{non_ascii:02x} off={offset} pos={pos}"),
                );
            }
        }
    }

    // Large buffer (> 1 KiB) tests NEON chunking and early-exit paths.
    let mut large = vec![b'x'; 4096];
    assert_all_is_ascii_paths(&large, "large ascii");
    for pos in [0, 15, 16, 31, 32, 1023, 1024, 2048, 4095] {
        large[pos] = 0x80;
        assert_all_is_ascii_paths(&large, &format!("large non_ascii pos={pos}"));
        large[pos] = b'x';
    }
}

#[test]
fn ascii_case_bytes_parity_all_alignments_and_utf8() {
    let all_bytes: Vec<u8> = (0..=255u8).cycle().take(512).collect();
    for offset in 0..128 {
        for len in [
            0, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 96, 128, 256,
        ] {
            assert_all_case_paths(
                &all_bytes[offset..offset + len],
                &format!("all_bytes off={offset} len={len}"),
            );
        }
    }

    // Verify UTF-8 multi-byte sequences stay byte-for-byte intact while ASCII
    // letters inside the same string are mapped.
    let text = "Hello, Straße! éΩ 日本語 😀 @AZ[`az{ 0123456789".repeat(8);
    let expected_upper: String = text
        .chars()
        .map(|c| {
            if c.is_ascii() {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect();
    let expected_lower: String = text
        .chars()
        .map(|c| {
            if c.is_ascii() {
                c.to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect();
    assert_eq!(bytes::ascii_case_string(&text, true), expected_upper);
    assert_eq!(bytes::ascii_case_string(&text, false), expected_lower);
}

#[test]
fn json_escape_extra_parity_all_alignments_and_serde_json() {
    let threshold = bytes::ESCAPE_VECTOR_THRESHOLD;
    let backing = vec![b'a'; 256];
    for offset in 0..128 {
        for len in [
            0,
            1,
            15,
            16,
            31,
            32,
            threshold - 1,
            threshold,
            threshold + 1,
            97,
            128,
        ] {
            assert_all_escape_extra_paths(
                &backing[offset..offset + len],
                &format!("clean off={offset} len={len}"),
            );
        }
    }

    let mix: Vec<u8> = (0u8..=0x7fu8)
        .chain(
            "é 日本\"\\\u{8}\t\n\u{c}\r\u{0}\u{1f}"
                .as_bytes()
                .iter()
                .copied(),
        )
        .collect();
    let mut long_mix = Vec::new();
    while long_mix.len() < 512 {
        long_mix.extend_from_slice(&mix);
    }
    for offset in 0..128 {
        for len in [
            0,
            1,
            7,
            16,
            32,
            threshold - 1,
            threshold,
            threshold + 1,
            160,
        ] {
            assert_all_escape_extra_paths(
                &long_mix[offset..offset + len],
                &format!("mix off={offset} len={len}"),
            );
        }
    }

    let valid_text = String::from_utf8(long_mix[..256].to_vec()).unwrap();
    let expected_len = serde_json::to_string(&valid_text).unwrap().len();
    assert_eq!(
        valid_text.len() + bytes::json_escape_extra(valid_text.as_bytes()) + 2,
        expected_len
    );
}

#[test]
fn applets_produce_exact_results_through_shared_kernels() {
    let ascii = "aBcDeF 123 zZ! ".repeat(32);
    let args = serde_json::Map::from_iter([("text".to_owned(), Value::String(ascii.clone()))]);
    assert_eq!(
        flow::applets::execute("text.upper", &args, &[]).unwrap(),
        Value::String(ascii.to_uppercase())
    );
    assert_eq!(
        flow::applets::execute("text.lower", &args, &[]).unwrap(),
        Value::String(ascii.to_lowercase())
    );

    let csv_text = "name,note\nalpha,\"hello, \"\"world\"\"\"\nbeta,plain field here\n";
    let parse_args =
        serde_json::Map::from_iter([("text".to_owned(), Value::String(csv_text.to_owned()))]);
    let table = flow::applets::execute("csv.parse", &parse_args, &[]).unwrap();
    assert_eq!(
        table,
        json!({
            "headers": ["name", "note"],
            "rows": [
                ["alpha", "hello, \"world\""],
                ["beta", "plain field here"],
            ]
        })
    );
    let stringify_args = serde_json::Map::from_iter([("table".to_owned(), table)]);
    assert_eq!(
        flow::applets::execute("csv.stringify", &stringify_args, &[]).unwrap(),
        Value::String(csv_text.replace('\n', "\r\n"))
    );

    let json_text = format!("{} \"quote\" \\slash\\ \u{0001}\t\n", "x".repeat(128));
    let json_args =
        serde_json::Map::from_iter([("value".to_owned(), Value::String(json_text.clone()))]);
    assert_eq!(
        flow::applets::execute("json.stringify", &json_args, &[]).unwrap(),
        Value::String(serde_json::to_string(&json_text).unwrap())
    );
}

#[test]
#[ignore = "SIMD byte kernel throughput microbenchmark"]
fn byte_kernel_throughput_reports_mb_per_second() {
    use std::hint::black_box;
    use std::time::Instant;

    const SIZE: usize = 4 * 1024 * 1024;
    const ITERS: usize = 64;

    fn report(label: &str, bytes_len: usize, mut run: impl FnMut()) {
        let started = Instant::now();
        for _ in 0..ITERS {
            run();
        }
        let elapsed = started.elapsed().as_secs_f64();
        let mb_per_sec = (bytes_len as f64 * ITERS as f64 / 1_000_000.0) / elapsed;
        eprintln!("{label} ({}): {mb_per_sec:.1} MB/s", bytes::active_isa());
    }

    let clean_ascii = vec![b'a'; SIZE];
    report("find_json_escape(dispatch)", SIZE, || {
        black_box(bytes::find_json_escape(black_box(&clean_ascii)));
    });
    report("find_json_escape(swar)", SIZE, || {
        black_box(isa_hooks::find_json_escape_swar(black_box(&clean_ascii)));
    });
    report("find_csv_special(dispatch)", SIZE, || {
        black_box(bytes::find_csv_special(black_box(&clean_ascii), b','));
    });
    report("find_csv_special(swar)", SIZE, || {
        black_box(isa_hooks::find_csv_special_swar(
            black_box(&clean_ascii),
            b',',
        ));
    });
    report("is_ascii_fast(dispatch)", SIZE, || {
        black_box(bytes::is_ascii_fast(black_box(&clean_ascii)));
    });
    report("is_ascii_fast(swar)", SIZE, || {
        black_box(isa_hooks::is_ascii_fast_swar(black_box(&clean_ascii)));
    });
    report("json_escape_extra(dispatch)", SIZE, || {
        black_box(bytes::json_escape_extra(black_box(&clean_ascii)));
    });
    report("json_escape_extra(scalar)", SIZE, || {
        black_box(isa_hooks::json_escape_extra_scalar(black_box(&clean_ascii)));
    });

    let mut work = vec![b'A'; SIZE];
    report("to_ascii_lower_bytes(dispatch)", SIZE, || {
        bytes::to_ascii_lower_bytes(black_box(&mut work));
    });
    report("to_ascii_upper_bytes(dispatch)", SIZE, || {
        bytes::to_ascii_upper_bytes(black_box(&mut work));
    });
    report("to_ascii_lower_swar", SIZE, || {
        isa_hooks::to_ascii_lower_swar(black_box(&mut work));
    });
    report("to_ascii_upper_swar", SIZE, || {
        isa_hooks::to_ascii_upper_swar(black_box(&mut work));
    });
}
