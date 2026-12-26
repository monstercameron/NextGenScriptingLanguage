//! RISC-V (`riscv64`) RVV detection, SWAR fallback parity, and CI contract
//! tests (issue #304).

#[allow(dead_code)]
#[path = "../src/bytes/mod.rs"]
mod bytes;

use bytes::isa_hooks;

const RISCV_V_BIT: usize = 1usize << (b'V' - b'A');
const RISCV_GC_MASK: usize = (1usize << (b'I' - b'A'))
    | (1usize << (b'M' - b'A'))
    | (1usize << (b'A' - b'A'))
    | (1usize << (b'F' - b'A'))
    | (1usize << (b'D' - b'A'))
    | (1usize << (b'C' - b'A'));

fn ref_is_ascii(input: &[u8]) -> bool {
    input.iter().all(|&byte| byte < 0x80)
}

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

fn ref_to_ascii_lower(input: &[u8]) -> Vec<u8> {
    input.iter().map(u8::to_ascii_lowercase).collect()
}

fn ref_to_ascii_upper(input: &[u8]) -> Vec<u8> {
    input.iter().map(u8::to_ascii_uppercase).collect()
}

#[test]
fn riscv_hwcap_has_v_matches_only_v_extension_bit() {
    assert!(!isa_hooks::riscv_hwcap_has_v(0));
    assert!(isa_hooks::riscv_hwcap_has_v(RISCV_V_BIT));
    assert!(!isa_hooks::riscv_hwcap_has_v(RISCV_GC_MASK));
    assert!(isa_hooks::riscv_hwcap_has_v(RISCV_GC_MASK | RISCV_V_BIT));
    assert!(isa_hooks::riscv_hwcap_has_v(usize::MAX));
    assert!(!isa_hooks::riscv_hwcap_has_v(usize::MAX & !RISCV_V_BIT));

    for shift in 0..usize::BITS {
        let bit = 1usize << shift;
        assert_eq!(
            isa_hooks::riscv_hwcap_has_v(bit),
            bit == RISCV_V_BIT,
            "unexpected result for hwcap bit {shift} (0x{bit:x})"
        );
    }
}

#[test]
fn active_isa_reports_valid_kernel_name_for_target() {
    let isa = bytes::active_isa();
    #[cfg(target_arch = "x86_64")]
    assert!(
        matches!(isa, "avx2" | "sse2"),
        "unexpected x86_64 isa: {isa}"
    );
    #[cfg(target_arch = "aarch64")]
    assert_eq!(isa, "neon");
    #[cfg(target_arch = "riscv64")]
    assert!(
        matches!(isa, "rvv" | "swar"),
        "unexpected riscv64 isa: {isa}"
    );
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )))]
    assert_eq!(isa, "swar");
}

#[test]
fn swar_fallback_matches_reference_for_all_byte_values_and_lengths() {
    let lengths = [
        0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 96, 128, 257,
    ];
    let delims = [b',', b';', b'\t', b'|'];

    for &len in &lengths {
        for offset in 0..16usize {
            let mut backing = vec![b'a'; offset + len];
            let clean = &backing[offset..offset + len];

            assert!(isa_hooks::is_ascii_fast_swar(clean));
            assert!(bytes::is_ascii_fast(clean));
            assert_eq!(isa_hooks::find_json_escape_swar(clean), None);
            assert_eq!(bytes::find_json_escape(clean), None);
            for &delim in &delims {
                assert_eq!(isa_hooks::find_csv_special_swar(clean, delim), None);
                assert_eq!(bytes::find_csv_special(clean, delim), None);
            }

            if len == 0 {
                continue;
            }

            for byte in 0..=255u8 {
                let pos = (byte as usize) % len;
                backing[offset..offset + len].fill(b'a');
                backing[offset + pos] = byte;
                let input = &backing[offset..offset + len];

                let expected_ascii = ref_is_ascii(input);
                assert_eq!(
                    isa_hooks::is_ascii_fast_swar(input),
                    expected_ascii,
                    "is_ascii_fast_swar len={len} off={offset} byte=0x{byte:02x}"
                );
                assert_eq!(bytes::is_ascii_fast(input), expected_ascii);

                let expected_json = ref_json_escape(input);
                assert_eq!(
                    isa_hooks::find_json_escape_swar(input),
                    expected_json,
                    "find_json_escape_swar len={len} off={offset} byte=0x{byte:02x}"
                );
                assert_eq!(bytes::find_json_escape(input), expected_json);

                for &delim in &delims {
                    let expected_csv = ref_csv_special(input, delim);
                    assert_eq!(
                        isa_hooks::find_csv_special_swar(input, delim),
                        expected_csv,
                        "find_csv_special_swar len={len} off={offset} byte=0x{byte:02x} delim=0x{delim:02x}"
                    );
                    assert_eq!(bytes::find_csv_special(input, delim), expected_csv);
                }

                let mut lower_swar = input.to_vec();
                let mut lower_dispatch = input.to_vec();
                isa_hooks::to_ascii_lower_swar(&mut lower_swar);
                bytes::to_ascii_lower_bytes(&mut lower_dispatch);
                let expected_lower = ref_to_ascii_lower(input);
                assert_eq!(lower_swar, expected_lower);
                assert_eq!(lower_dispatch, expected_lower);

                let mut upper_swar = input.to_vec();
                let mut upper_dispatch = input.to_vec();
                isa_hooks::to_ascii_upper_swar(&mut upper_swar);
                bytes::to_ascii_upper_bytes(&mut upper_dispatch);
                let expected_upper = ref_to_ascii_upper(input);
                assert_eq!(upper_swar, expected_upper);
                assert_eq!(upper_dispatch, expected_upper);
            }
        }
    }
}

#[test]
fn swar_case_conversion_preserves_all_non_ascii_and_utf8_bytes() {
    let sample: Vec<u8> = (0..=255u8).collect();
    let mut lower = sample.clone();
    let mut upper = sample.clone();
    isa_hooks::to_ascii_lower_swar(&mut lower);
    isa_hooks::to_ascii_upper_swar(&mut upper);
    assert_eq!(lower, ref_to_ascii_lower(&sample));
    assert_eq!(upper, ref_to_ascii_upper(&sample));

    let text = "Hello, Wörld! 日本語 🚀 AbC-123_zXy";
    let mut lower_utf8 = text.as_bytes().to_vec();
    let mut upper_utf8 = text.as_bytes().to_vec();
    isa_hooks::to_ascii_lower_swar(&mut lower_utf8);
    isa_hooks::to_ascii_upper_swar(&mut upper_utf8);
    assert_eq!(
        std::str::from_utf8(&lower_utf8).unwrap(),
        "hello, wörld! 日本語 🚀 abc-123_zxy"
    );
    assert_eq!(
        std::str::from_utf8(&upper_utf8).unwrap(),
        "HELLO, WöRLD! 日本語 🚀 ABC-123_ZXY"
    );
}

#[cfg(all(target_arch = "riscv64", target_feature = "v"))]
#[test]
fn rvv_hooks_match_swar_reference_when_v_is_enabled() {
    if !bytes::riscv_has_vector_extension() {
        return;
    }
    let sample: Vec<u8> = (0..=255u8).collect();
    assert_eq!(
        isa_hooks::is_ascii_fast_rvv(&sample),
        isa_hooks::is_ascii_fast_swar(&sample)
    );
    assert_eq!(
        isa_hooks::find_json_escape_rvv(&sample),
        isa_hooks::find_json_escape_swar(&sample)
    );
    assert_eq!(
        isa_hooks::find_csv_special_rvv(&sample, b','),
        isa_hooks::find_csv_special_swar(&sample, b',')
    );

    let mut rvv_lower = sample.clone();
    let mut swar_lower = sample.clone();
    isa_hooks::to_ascii_lower_rvv(&mut rvv_lower);
    isa_hooks::to_ascii_lower_swar(&mut swar_lower);
    assert_eq!(rvv_lower, swar_lower);

    let mut rvv_upper = sample.clone();
    let mut swar_upper = sample.clone();
    isa_hooks::to_ascii_upper_rvv(&mut rvv_upper);
    isa_hooks::to_ascii_upper_swar(&mut swar_upper);
    assert_eq!(rvv_upper, swar_upper);
}

fn is_40_char_sha_pin(reference: &str) -> bool {
    let Some((_, sha)) = reference.rsplit_once('@') else {
        return false;
    };
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[test]
fn platforms_workflow_contains_pinned_linux_riscv64_job() {
    let workflow_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".github")
        .join("workflows")
        .join("platforms.yml");
    let content = std::fs::read_to_string(&workflow_path)
        .expect("platforms.yml should be readable from CARGO_MANIFEST_DIR");

    let lines: Vec<&str> = content.lines().collect();
    let job_start = lines
        .iter()
        .position(|line| line.trim_end() == "  linux-riscv64:")
        .expect("platforms.yml should define a linux-riscv64 job");

    let mut job_lines = Vec::new();
    for line in &lines[job_start + 1..] {
        if !line.trim().is_empty() && !line.starts_with("    ") {
            break;
        }
        job_lines.push(*line);
    }
    let job_block = job_lines.join("\n");

    assert!(
        job_block.contains("riscv64gc-unknown-linux-gnu"),
        "linux-riscv64 job must target riscv64gc-unknown-linux-gnu"
    );
    assert!(
        job_block.contains("continue-on-error: true"),
        "linux-riscv64 job must be non-blocking (continue-on-error: true)"
    );

    let mut uses_count = 0usize;
    for line in &lines {
        let trimmed = line.trim();
        let rest = if let Some(after) = trimmed.strip_prefix("- uses:") {
            Some(after)
        } else {
            trimmed.strip_prefix("uses:")
        };
        if let Some(after) = rest {
            let reference = after.split('#').next().unwrap_or("").trim();
            uses_count += 1;
            assert!(
                is_40_char_sha_pin(reference),
                "uses: reference must be pinned to a 40-char SHA: {reference}"
            );
        }
    }
    assert!(
        uses_count > 0,
        "expected at least one uses: reference in platforms.yml"
    );
}
