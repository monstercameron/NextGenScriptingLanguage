//! Shared multi-ISA byte kernels with runtime dispatch and portable SWAR
//! fallbacks.
//!
//! Supported paths:
//! - `x86_64`: AVX2 (runtime-detected via `is_x86_feature_detected!("avx2")`)
//!   with baseline SSE2 fallback.
//! - `aarch64`: baseline NEON.
//! - `riscv64`: runtime V-extension detection via `getauxval(AT_HWCAP)` bit
//!   `('V' - 'A')` on Linux, with RVV byte-kernel entry points when compiled
//!   with `target_feature = "v"` and portable SWAR fallback otherwise.
//! - All other targets (including `wasm32`): portable 8-byte SWAR / scalar.

/// Inputs at or above this length use the vector JSON escape counter where the
/// CPU supports it; shorter inputs stay on the scalar counter so dispatch never
/// costs more than the few bytes it would scan.
pub(crate) const ESCAPE_VECTOR_THRESHOLD: usize = 64;

const SWAR_LO: u64 = 0x0101_0101_0101_0101;
const SWAR_HI: u64 = 0x8080_8080_8080_8080;

/// Bit mask for the RISC-V vector (`V`) extension in Linux `AT_HWCAP`.
#[allow(dead_code)]
const RISCV_HWCAP_ISA_V: usize = 1usize << (b'V' - b'A');

/// Return `true` when a Linux `AT_HWCAP` bitmask advertises the RISC-V `V`
/// vector extension.
#[allow(dead_code)]
#[inline]
pub(crate) const fn riscv_hwcap_has_v(hwcap: usize) -> bool {
    (hwcap & RISCV_HWCAP_ISA_V) != 0
}

/// Detect the RISC-V `V` vector extension at runtime on Linux via
/// `getauxval(AT_HWCAP)`. Non-Linux `riscv64` targets fall back to `false`.
#[cfg(target_arch = "riscv64")]
#[inline]
pub(crate) fn riscv_has_vector_extension() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::sync::OnceLock;
        static HAS_V: OnceLock<bool> = OnceLock::new();
        *HAS_V.get_or_init(|| {
            // SAFETY: `getauxval` is a thread-safe libc call taking the
            // constant `AT_HWCAP` key with no pointer arguments or aliasing
            // preconditions, and returning the kernel capability bitmask.
            let hwcap = unsafe { libc::getauxval(libc::AT_HWCAP) as usize };
            riscv_hwcap_has_v(hwcap)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Name of the SIMD/scalar kernel selected on the current CPU at runtime.
#[allow(dead_code)]
pub(crate) fn active_isa() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            "avx2"
        } else {
            "sse2"
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        "neon"
    }
    #[cfg(target_arch = "riscv64")]
    {
        if riscv_has_vector_extension() {
            "rvv"
        } else {
            "swar"
        }
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )))]
    {
        "swar"
    }
}

#[inline]
fn has_zero_byte(word: u64) -> bool {
    word.wrapping_sub(SWAR_LO) & !word & SWAR_HI != 0
}

/// True when some byte in `word` is strictly less than `limit` (`1..=128`).
/// No false positives are possible; the least-significant matching byte never
/// receives a borrow from an earlier lane, so no false negatives are possible.
#[inline]
fn has_byte_less_than(word: u64, limit: u8) -> bool {
    word.wrapping_sub(SWAR_LO.wrapping_mul(u64::from(limit))) & !word & SWAR_HI != 0
}

#[inline]
fn is_json_escape(byte: u8) -> bool {
    byte < 0x20 || byte == b'"' || byte == b'\\'
}

#[inline]
fn is_csv_special(byte: u8, delim: u8) -> bool {
    byte == delim || byte == b'"' || byte == b'\n' || byte == b'\r'
}

/// Count newline bytes.
pub(crate) fn count_newlines(input: &[u8]) -> usize {
    input.iter().filter(|&&byte| byte == b'\n').count()
}

/// Return `true` when every byte in `bytes` is ASCII (`< 0x80`).
pub(crate) fn is_ascii_fast(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::is_x86_feature_detected!("avx2") {
            return {
                // SAFETY: AVX2 was just detected at runtime. The callee only
                // reads inside `bytes` with unaligned loads and checks the tail
                // with SWAR.
                unsafe { is_ascii_fast_avx2(bytes) }
            };
        }
        if bytes.len() >= 16 {
            return {
                // SAFETY: SSE2 is guaranteed on x86_64. The callee only reads
                // inside `bytes` with unaligned loads and checks the tail with
                // SWAR.
                unsafe { is_ascii_fast_sse2(bytes) }
            };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 {
            return {
                // SAFETY: NEON is guaranteed on aarch64. The callee only reads
                // inside `bytes` with unaligned loads and checks the tail with
                // SWAR.
                unsafe { is_ascii_fast_neon(bytes) }
            };
        }
    }
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        if bytes.len() >= 16 && riscv_has_vector_extension() {
            return {
                // SAFETY: `riscv_has_vector_extension()` confirmed the RVV
                // extension at runtime and `target_feature = "v"` is enabled
                // for this build. The callee only reads within `bytes`.
                unsafe { is_ascii_fast_rvv(bytes) }
            };
        }
    }
    is_ascii_fast_swar(bytes)
}

fn is_ascii_fast_swar(bytes: &[u8]) -> bool {
    let (blocks, remainder) = bytes.as_chunks::<8>();
    for block in blocks {
        if u64::from_le_bytes(*block) & SWAR_HI != 0 {
            return false;
        }
    }
    remainder.iter().all(|&byte| byte < 0x80)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn is_ascii_fast_sse2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks::<16>();
    let all_ascii = {
        // SAFETY: the caller guarantees SSE2 is available. `as_chunks::<16>()`
        // yields arrays of exactly 16 bytes, so every unaligned load stays in
        // bounds.
        unsafe {
            let mut ok = true;
            for block in blocks {
                let values = _mm_loadu_si128(block.as_ptr().cast::<__m128i>());
                if _mm_movemask_epi8(values) != 0 {
                    ok = false;
                    break;
                }
            }
            ok
        }
    };
    all_ascii && is_ascii_fast_swar(remainder)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_ascii_fast_avx2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks::<32>();
    let all_ascii = {
        // SAFETY: the caller guarantees AVX2 is available. `as_chunks::<32>()`
        // yields arrays of exactly 32 bytes, so every unaligned load stays in
        // bounds.
        unsafe {
            let mut ok = true;
            for block in blocks {
                let values = _mm256_loadu_si256(block.as_ptr().cast::<__m256i>());
                if _mm256_movemask_epi8(values) != 0 {
                    ok = false;
                    break;
                }
            }
            ok
        }
    };
    all_ascii && is_ascii_fast_swar(remainder)
}

#[cfg(target_arch = "aarch64")]
unsafe fn is_ascii_fast_neon(bytes: &[u8]) -> bool {
    use std::arch::aarch64::*;
    let (blocks, remainder) = bytes.as_chunks::<16>();
    let all_ascii = {
        // SAFETY: NEON is part of the aarch64 baseline. `as_chunks::<16>()`
        // yields arrays of exactly 16 bytes, so every load stays in bounds.
        unsafe {
            let mut ok = true;
            for chunk in blocks.chunks(64) {
                let mut or_acc = vdupq_n_u8(0);
                for block in chunk {
                    let values = vld1q_u8(block.as_ptr());
                    or_acc = vorrq_u8(or_acc, values);
                }
                if (vmaxvq_u8(or_acc) & 0x80) != 0 {
                    ok = false;
                    break;
                }
            }
            ok
        }
    };
    all_ascii && is_ascii_fast_swar(remainder)
}

/// RVV ASCII check entry point for `riscv64` builds compiled with
/// `target_feature = "v"`. Currently delegates to the verified SWAR kernel
/// until inline RVV `asm!` loops are benchmarked and validated under
/// `qemu-riscv64` and real hardware.
///
/// # Safety
/// Callers must ensure the RISC-V `V` extension is available at runtime.
#[cfg(all(target_arch = "riscv64", target_feature = "v"))]
unsafe fn is_ascii_fast_rvv(bytes: &[u8]) -> bool {
    is_ascii_fast_swar(bytes)
}

/// Convert ASCII uppercase letters (`A`..=`Z`) in `bytes` to lowercase in
/// place, leaving every other byte (including non-ASCII UTF-8) unchanged.
pub(crate) fn to_ascii_lower_bytes(bytes: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected at runtime. The callee only
            // reads and writes inside `bytes` with unaligned vector ops and
            // handles the tail with SWAR.
            unsafe { to_ascii_lower_avx2(bytes) };
            return;
        }
        if bytes.len() >= 16 {
            // SAFETY: SSE2 is guaranteed on x86_64. The callee only reads
            // and writes inside `bytes` with unaligned vector ops and
            // handles the tail with SWAR.
            unsafe { to_ascii_lower_sse2(bytes) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 {
            // SAFETY: NEON is guaranteed on aarch64. The callee only reads
            // and writes inside `bytes` with unaligned vector ops and
            // handles the tail with SWAR.
            unsafe { to_ascii_lower_neon(bytes) };
            return;
        }
    }
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        if bytes.len() >= 16 && riscv_has_vector_extension() {
            // SAFETY: `riscv_has_vector_extension()` confirmed the RVV
            // extension at runtime and `target_feature = "v"` is enabled
            // for this build. The callee only modifies bytes within `bytes`.
            unsafe { to_ascii_lower_rvv(bytes) };
            return;
        }
    }
    to_ascii_lower_swar(bytes);
}

/// Convert ASCII lowercase letters (`a`..=`z`) in `bytes` to uppercase in
/// place, leaving every other byte (including non-ASCII UTF-8) unchanged.
pub(crate) fn to_ascii_upper_bytes(bytes: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected at runtime. The callee only
            // reads and writes inside `bytes` with unaligned vector ops and
            // handles the tail with SWAR.
            unsafe { to_ascii_upper_avx2(bytes) };
            return;
        }
        if bytes.len() >= 16 {
            // SAFETY: SSE2 is guaranteed on x86_64. The callee only reads
            // and writes inside `bytes` with unaligned vector ops and
            // handles the tail with SWAR.
            unsafe { to_ascii_upper_sse2(bytes) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 {
            // SAFETY: NEON is guaranteed on aarch64. The callee only reads
            // and writes inside `bytes` with unaligned vector ops and
            // handles the tail with SWAR.
            unsafe { to_ascii_upper_neon(bytes) };
            return;
        }
    }
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        if bytes.len() >= 16 && riscv_has_vector_extension() {
            // SAFETY: `riscv_has_vector_extension()` confirmed the RVV
            // extension at runtime and `target_feature = "v"` is enabled
            // for this build. The callee only modifies bytes within `bytes`.
            unsafe { to_ascii_upper_rvv(bytes) };
            return;
        }
    }
    to_ascii_upper_swar(bytes);
}

fn to_ascii_lower_swar(bytes: &mut [u8]) {
    const GE_A: u64 = SWAR_LO * (128 - b'A') as u64;
    const LT_Z1: u64 = SWAR_LO * (127 - b'Z') as u64;
    let (blocks, remainder) = bytes.as_chunks_mut::<8>();
    for block in blocks {
        let word = u64::from_le_bytes(*block);
        let low7 = word & !SWAR_HI;
        let is_ascii = !word & SWAR_HI;
        let mask = (low7.wrapping_add(GE_A) & !low7.wrapping_add(LT_Z1)) & is_ascii;
        let out = word | (mask >> 2);
        *block = out.to_le_bytes();
    }
    for byte in remainder {
        byte.make_ascii_lowercase();
    }
}

fn to_ascii_upper_swar(bytes: &mut [u8]) {
    const GE_A: u64 = SWAR_LO * (128 - b'a') as u64;
    const LT_Z1: u64 = SWAR_LO * (127 - b'z') as u64;
    let (blocks, remainder) = bytes.as_chunks_mut::<8>();
    for block in blocks {
        let word = u64::from_le_bytes(*block);
        let low7 = word & !SWAR_HI;
        let is_ascii = !word & SWAR_HI;
        let mask = (low7.wrapping_add(GE_A) & !low7.wrapping_add(LT_Z1)) & is_ascii;
        let out = word ^ (mask >> 2);
        *block = out.to_le_bytes();
    }
    for byte in remainder {
        byte.make_ascii_uppercase();
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn to_ascii_lower_sse2(bytes: &mut [u8]) {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks_mut::<16>();
    // SAFETY: the caller guarantees SSE2 is available. `as_chunks_mut::<16>()`
    // yields disjoint arrays of exactly 16 bytes, so every unaligned load
    // and store stays in bounds.
    unsafe {
        // Shifting by (128 - b'A') = 63 maps 'A'..='Z' to signed -128..=-103.
        let shift = _mm_set1_epi8(63);
        let upper_bound = _mm_set1_epi8(-102);
        let bit5 = _mm_set1_epi8(0x20);
        for block in blocks {
            let ptr = block.as_mut_ptr().cast::<__m128i>();
            let values = _mm_loadu_si128(ptr);
            let is_upper = _mm_cmpgt_epi8(upper_bound, _mm_add_epi8(values, shift));
            let out = _mm_or_si128(values, _mm_and_si128(is_upper, bit5));
            _mm_storeu_si128(ptr, out);
        }
    }
    to_ascii_lower_swar(remainder);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn to_ascii_lower_avx2(bytes: &mut [u8]) {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks_mut::<32>();
    // SAFETY: the caller guarantees AVX2 is available. `as_chunks_mut::<32>()`
    // yields disjoint arrays of exactly 32 bytes, so every unaligned load
    // and store stays in bounds.
    unsafe {
        // Shifting by (128 - b'A') = 63 maps 'A'..='Z' to signed -128..=-103.
        let shift = _mm256_set1_epi8(63);
        let upper_bound = _mm256_set1_epi8(-102);
        let bit5 = _mm256_set1_epi8(0x20);
        for block in blocks {
            let ptr = block.as_mut_ptr().cast::<__m256i>();
            let values = _mm256_loadu_si256(ptr);
            let is_upper = _mm256_cmpgt_epi8(upper_bound, _mm256_add_epi8(values, shift));
            let out = _mm256_or_si256(values, _mm256_and_si256(is_upper, bit5));
            _mm256_storeu_si256(ptr, out);
        }
    }
    to_ascii_lower_swar(remainder);
}

#[cfg(target_arch = "aarch64")]
unsafe fn to_ascii_lower_neon(bytes: &mut [u8]) {
    use std::arch::aarch64::*;
    let (blocks, remainder) = bytes.as_chunks_mut::<16>();
    // SAFETY: NEON is part of the aarch64 baseline. `as_chunks_mut::<16>()`
    // yields disjoint arrays of exactly 16 bytes, so every load and store
    // stays in bounds.
    unsafe {
        let base = vdupq_n_u8(b'A');
        let count = vdupq_n_u8(26);
        let bit5 = vdupq_n_u8(0x20);
        for block in blocks {
            let ptr = block.as_mut_ptr();
            let values = vld1q_u8(ptr);
            let is_upper = vcltq_u8(vsubq_u8(values, base), count);
            let out = vorrq_u8(values, vandq_u8(is_upper, bit5));
            vst1q_u8(ptr, out);
        }
    }
    to_ascii_lower_swar(remainder);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn to_ascii_upper_sse2(bytes: &mut [u8]) {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks_mut::<16>();
    // SAFETY: the caller guarantees SSE2 is available. `as_chunks_mut::<16>()`
    // yields disjoint arrays of exactly 16 bytes, so every unaligned load
    // and store stays in bounds.
    unsafe {
        // Shifting by (128 - b'a') = 31 maps 'a'..='z' to signed -128..=-103.
        let shift = _mm_set1_epi8(31);
        let upper_bound = _mm_set1_epi8(-102);
        let bit5 = _mm_set1_epi8(0x20);
        for block in blocks {
            let ptr = block.as_mut_ptr().cast::<__m128i>();
            let values = _mm_loadu_si128(ptr);
            let is_lower = _mm_cmpgt_epi8(upper_bound, _mm_add_epi8(values, shift));
            let out = _mm_xor_si128(values, _mm_and_si128(is_lower, bit5));
            _mm_storeu_si128(ptr, out);
        }
    }
    to_ascii_upper_swar(remainder);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn to_ascii_upper_avx2(bytes: &mut [u8]) {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks_mut::<32>();
    // SAFETY: the caller guarantees AVX2 is available. `as_chunks_mut::<32>()`
    // yields disjoint arrays of exactly 32 bytes, so every unaligned load
    // and store stays in bounds.
    unsafe {
        // Shifting by (128 - b'a') = 31 maps 'a'..='z' to signed -128..=-103.
        let shift = _mm256_set1_epi8(31);
        let upper_bound = _mm256_set1_epi8(-102);
        let bit5 = _mm256_set1_epi8(0x20);
        for block in blocks {
            let ptr = block.as_mut_ptr().cast::<__m256i>();
            let values = _mm256_loadu_si256(ptr);
            let is_lower = _mm256_cmpgt_epi8(upper_bound, _mm256_add_epi8(values, shift));
            let out = _mm256_xor_si256(values, _mm256_and_si256(is_lower, bit5));
            _mm256_storeu_si256(ptr, out);
        }
    }
    to_ascii_upper_swar(remainder);
}

#[cfg(target_arch = "aarch64")]
unsafe fn to_ascii_upper_neon(bytes: &mut [u8]) {
    use std::arch::aarch64::*;
    let (blocks, remainder) = bytes.as_chunks_mut::<16>();
    // SAFETY: NEON is part of the aarch64 baseline. `as_chunks_mut::<16>()`
    // yields disjoint arrays of exactly 16 bytes, so every load and store
    // stays in bounds.
    unsafe {
        let base = vdupq_n_u8(b'a');
        let count = vdupq_n_u8(26);
        let bit5 = vdupq_n_u8(0x20);
        for block in blocks {
            let ptr = block.as_mut_ptr();
            let values = vld1q_u8(ptr);
            let is_lower = vcltq_u8(vsubq_u8(values, base), count);
            let out = veorq_u8(values, vandq_u8(is_lower, bit5));
            vst1q_u8(ptr, out);
        }
    }
    to_ascii_upper_swar(remainder);
}

/// RVV ASCII lowercase conversion entry point for `riscv64` builds compiled
/// with `target_feature = "v"`. Currently delegates to the verified SWAR kernel.
///
/// # Safety
/// Callers must ensure the RISC-V `V` extension is available at runtime.
#[cfg(all(target_arch = "riscv64", target_feature = "v"))]
unsafe fn to_ascii_lower_rvv(bytes: &mut [u8]) {
    to_ascii_lower_swar(bytes);
}

/// RVV ASCII uppercase conversion entry point for `riscv64` builds compiled
/// with `target_feature = "v"`. Currently delegates to the verified SWAR kernel.
///
/// # Safety
/// Callers must ensure the RISC-V `V` extension is available at runtime.
#[cfg(all(target_arch = "riscv64", target_feature = "v"))]
unsafe fn to_ascii_upper_rvv(bytes: &mut [u8]) {
    to_ascii_upper_swar(bytes);
}

/// Map the ASCII letters of `text` to one case, leaving every other character
/// unchanged. The result equals the Unicode mapping whenever `text` is ASCII,
/// and non-ASCII characters are copied through as they are.
pub(crate) fn ascii_case_string(text: &str, upper: bool) -> String {
    let mut out = text.as_bytes().to_vec();
    if upper {
        to_ascii_upper_bytes(&mut out);
    } else {
        to_ascii_lower_bytes(&mut out);
    }
    // SAFETY: `to_ascii_upper_bytes` and `to_ascii_lower_bytes` only
    // toggle bit 5 of ASCII letters (`0x41..=0x5a` <-> `0x61..=0x7a`) and
    // leave every other byte (including all UTF-8 multi-byte sequences)
    // unchanged, so valid UTF-8 remains valid UTF-8.
    unsafe { String::from_utf8_unchecked(out) }
}

/// Find the first byte that requires JSON string escaping: any control byte
/// `< 0x20`, `b'"'`, or `b'\\'`.
pub(crate) fn find_json_escape(bytes: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::is_x86_feature_detected!("avx2") {
            return {
                // SAFETY: AVX2 was just detected at runtime. The callee only
                // reads inside `bytes` with unaligned loads and scans the tail
                // with SWAR.
                unsafe { find_json_escape_avx2(bytes) }
            };
        }
        if bytes.len() >= 16 {
            return {
                // SAFETY: SSE2 is guaranteed on x86_64. The callee only reads
                // inside `bytes` with unaligned loads and scans the tail with
                // SWAR.
                unsafe { find_json_escape_sse2(bytes) }
            };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 {
            return {
                // SAFETY: NEON is guaranteed on aarch64. The callee only reads
                // inside `bytes` with unaligned loads and scans the tail with
                // SWAR.
                unsafe { find_json_escape_neon(bytes) }
            };
        }
    }
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        if bytes.len() >= 16 && riscv_has_vector_extension() {
            return {
                // SAFETY: `riscv_has_vector_extension()` confirmed the RVV
                // extension at runtime and `target_feature = "v"` is enabled
                // for this build. The callee only reads within `bytes`.
                unsafe { find_json_escape_rvv(bytes) }
            };
        }
    }
    find_json_escape_swar(bytes)
}

fn find_json_escape_swar(bytes: &[u8]) -> Option<usize> {
    const QUOTE: u64 = SWAR_LO * b'"' as u64;
    const BACKSLASH: u64 = SWAR_LO * b'\\' as u64;
    let (blocks, remainder) = bytes.as_chunks::<8>();
    for (index, block) in blocks.iter().enumerate() {
        let word = u64::from_le_bytes(*block);
        if has_byte_less_than(word, 0x20)
            || has_zero_byte(word ^ QUOTE)
            || has_zero_byte(word ^ BACKSLASH)
        {
            return block
                .iter()
                .position(|&byte| is_json_escape(byte))
                .map(|pos| index * 8 + pos);
        }
    }
    let base = blocks.len() * 8;
    remainder
        .iter()
        .position(|&byte| is_json_escape(byte))
        .map(|pos| base + pos)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn find_json_escape_sse2(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks::<16>();
    let found = {
        // SAFETY: the caller guarantees SSE2 is available. `as_chunks::<16>()`
        // yields arrays of exactly 16 bytes, so every unaligned load stays in
        // bounds.
        unsafe {
            let quote = _mm_set1_epi8(b'"' as i8);
            let backslash = _mm_set1_epi8(b'\\' as i8);
            // `max_epu8(v, 0x1f) == 0x1f` holds exactly for unsigned bytes < 0x20.
            let ctrl_ceiling = _mm_set1_epi8(0x1f);
            let mut hit_pos = None;
            for (index, block) in blocks.iter().enumerate() {
                let values = _mm_loadu_si128(block.as_ptr().cast::<__m128i>());
                let is_ctrl = _mm_cmpeq_epi8(_mm_max_epu8(values, ctrl_ceiling), ctrl_ceiling);
                let is_quote = _mm_cmpeq_epi8(values, quote);
                let is_backslash = _mm_cmpeq_epi8(values, backslash);
                let hit = _mm_or_si128(is_ctrl, _mm_or_si128(is_quote, is_backslash));
                let mask = _mm_movemask_epi8(hit);
                if mask != 0 {
                    hit_pos = Some(index * 16 + mask.trailing_zeros() as usize);
                    break;
                }
            }
            hit_pos
        }
    };
    found.or_else(|| find_json_escape_swar(remainder).map(|pos| blocks.len() * 16 + pos))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_json_escape_avx2(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks::<32>();
    let found = {
        // SAFETY: the caller guarantees AVX2 is available. `as_chunks::<32>()`
        // yields arrays of exactly 32 bytes, so every unaligned load stays in
        // bounds.
        unsafe {
            let quote = _mm256_set1_epi8(b'"' as i8);
            let backslash = _mm256_set1_epi8(b'\\' as i8);
            // `max_epu8(v, 0x1f) == 0x1f` holds exactly for unsigned bytes < 0x20.
            let ctrl_ceiling = _mm256_set1_epi8(0x1f);
            let mut hit_pos = None;
            for (index, block) in blocks.iter().enumerate() {
                let values = _mm256_loadu_si256(block.as_ptr().cast::<__m256i>());
                let is_ctrl =
                    _mm256_cmpeq_epi8(_mm256_max_epu8(values, ctrl_ceiling), ctrl_ceiling);
                let is_quote = _mm256_cmpeq_epi8(values, quote);
                let is_backslash = _mm256_cmpeq_epi8(values, backslash);
                let hit = _mm256_or_si256(is_ctrl, _mm256_or_si256(is_quote, is_backslash));
                let mask = _mm256_movemask_epi8(hit);
                if mask != 0 {
                    hit_pos = Some(index * 32 + mask.trailing_zeros() as usize);
                    break;
                }
            }
            hit_pos
        }
    };
    found.or_else(|| find_json_escape_swar(remainder).map(|pos| blocks.len() * 32 + pos))
}

#[cfg(target_arch = "aarch64")]
unsafe fn find_json_escape_neon(bytes: &[u8]) -> Option<usize> {
    use std::arch::aarch64::*;
    let (blocks, remainder) = bytes.as_chunks::<16>();
    let found = {
        // SAFETY: NEON is part of the aarch64 baseline. `as_chunks::<16>()`
        // yields arrays of exactly 16 bytes, so every load stays in bounds.
        unsafe {
            let quote = vdupq_n_u8(b'"');
            let backslash = vdupq_n_u8(b'\\');
            let ctrl_limit = vdupq_n_u8(0x20);
            let mut hit_pos = None;
            for (index, block) in blocks.iter().enumerate() {
                let values = vld1q_u8(block.as_ptr());
                let is_ctrl = vcltq_u8(values, ctrl_limit);
                let is_quote = vceqq_u8(values, quote);
                let is_backslash = vceqq_u8(values, backslash);
                let hit = vorrq_u8(is_ctrl, vorrq_u8(is_quote, is_backslash));
                if vmaxvq_u8(hit) != 0 {
                    hit_pos = block
                        .iter()
                        .position(|&byte| is_json_escape(byte))
                        .map(|pos| index * 16 + pos);
                    break;
                }
            }
            hit_pos
        }
    };
    found.or_else(|| find_json_escape_swar(remainder).map(|pos| blocks.len() * 16 + pos))
}

/// RVV JSON escape scan entry point for `riscv64` builds compiled with
/// `target_feature = "v"`. Currently delegates to the verified SWAR kernel.
///
/// # Safety
/// Callers must ensure the RISC-V `V` extension is available at runtime.
#[cfg(all(target_arch = "riscv64", target_feature = "v"))]
unsafe fn find_json_escape_rvv(bytes: &[u8]) -> Option<usize> {
    find_json_escape_swar(bytes)
}

/// Extra bytes serde_json's compact encoding adds for `bytes`: `"` and `\`
/// and the short control escapes add one byte each, other control bytes add
/// five each (`\u00XX`), and every other byte is copied as-is.
pub(crate) fn json_escape_extra(bytes: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= ESCAPE_VECTOR_THRESHOLD {
            if std::is_x86_feature_detected!("avx2") {
                return {
                    // SAFETY: AVX2 was just detected at runtime. The callee
                    // only reads inside `bytes` with unaligned loads and counts
                    // the tail scalarly.
                    unsafe { json_escape_extra_avx2(bytes) }
                };
            }
            return {
                // SAFETY: SSE2 is guaranteed on x86_64. The callee only reads
                // inside `bytes` with unaligned loads and counts the tail
                // scalarly.
                unsafe { json_escape_extra_sse2(bytes) }
            };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= ESCAPE_VECTOR_THRESHOLD {
            return {
                // SAFETY: NEON is guaranteed on aarch64. The callee only reads
                // inside `bytes` with unaligned loads and counts the tail
                // scalarly.
                unsafe { json_escape_extra_neon(bytes) }
            };
        }
    }
    json_escape_extra_scalar(bytes)
}

fn json_escape_extra_scalar(bytes: &[u8]) -> usize {
    let mut extra = 0usize;
    for byte in bytes {
        extra += match byte {
            b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 1,
            0x00..=0x1f => 5,
            _ => 0,
        };
    }
    extra
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn json_escape_extra_sse2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks::<16>();
    let vector = {
        // SAFETY: the caller guarantees SSE2 is available. `as_chunks::<16>()`
        // yields arrays of exactly 16 bytes, so every unaligned load stays in
        // bounds, and the remainder is counted scalarly outside this block.
        unsafe {
            let quote = _mm_set1_epi8(b'"' as i8);
            let backslash = _mm_set1_epi8(b'\\' as i8);
            let ctrl_ceiling = _mm_set1_epi8(0x1f);
            let short = [
                _mm_set1_epi8(0x08),
                _mm_set1_epi8(0x09),
                _mm_set1_epi8(0x0a),
                _mm_set1_epi8(0x0c),
                _mm_set1_epi8(0x0d),
            ];
            let mut quote_bs = 0usize;
            let mut ctrl = 0usize;
            let mut short_ctrl = 0usize;
            for block in blocks {
                let values = _mm_loadu_si128(block.as_ptr().cast::<__m128i>());
                let is_quote_bs = _mm_or_si128(
                    _mm_cmpeq_epi8(values, quote),
                    _mm_cmpeq_epi8(values, backslash),
                );
                let is_ctrl = _mm_cmpeq_epi8(_mm_max_epu8(values, ctrl_ceiling), ctrl_ceiling);
                let quote_bs_mask = _mm_movemask_epi8(is_quote_bs);
                let ctrl_mask = _mm_movemask_epi8(is_ctrl);
                if (quote_bs_mask | ctrl_mask) == 0 {
                    continue;
                }
                quote_bs += quote_bs_mask.count_ones() as usize;
                if ctrl_mask != 0 {
                    ctrl += ctrl_mask.count_ones() as usize;
                    let mut is_short = _mm_cmpeq_epi8(values, short[0]);
                    for target in &short[1..] {
                        is_short = _mm_or_si128(is_short, _mm_cmpeq_epi8(values, *target));
                    }
                    short_ctrl += _mm_movemask_epi8(is_short).count_ones() as usize;
                }
            }
            quote_bs + short_ctrl + (ctrl - short_ctrl) * 5
        }
    };
    vector + json_escape_extra_scalar(remainder)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn json_escape_extra_avx2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks::<32>();
    let vector = {
        // SAFETY: the caller guarantees AVX2 is available. `as_chunks::<32>()`
        // yields arrays of exactly 32 bytes, so every unaligned load stays in
        // bounds, and the remainder is counted scalarly outside this block.
        unsafe {
            let quote = _mm256_set1_epi8(b'"' as i8);
            let backslash = _mm256_set1_epi8(b'\\' as i8);
            let ctrl_ceiling = _mm256_set1_epi8(0x1f);
            let short = [
                _mm256_set1_epi8(0x08),
                _mm256_set1_epi8(0x09),
                _mm256_set1_epi8(0x0a),
                _mm256_set1_epi8(0x0c),
                _mm256_set1_epi8(0x0d),
            ];
            let mut quote_bs = 0usize;
            let mut ctrl = 0usize;
            let mut short_ctrl = 0usize;
            for block in blocks {
                let values = _mm256_loadu_si256(block.as_ptr().cast::<__m256i>());
                let is_quote_bs = _mm256_or_si256(
                    _mm256_cmpeq_epi8(values, quote),
                    _mm256_cmpeq_epi8(values, backslash),
                );
                let is_ctrl =
                    _mm256_cmpeq_epi8(_mm256_max_epu8(values, ctrl_ceiling), ctrl_ceiling);
                let quote_bs_mask = _mm256_movemask_epi8(is_quote_bs);
                let ctrl_mask = _mm256_movemask_epi8(is_ctrl);
                if (quote_bs_mask | ctrl_mask) == 0 {
                    continue;
                }
                quote_bs += quote_bs_mask.count_ones() as usize;
                if ctrl_mask != 0 {
                    ctrl += ctrl_mask.count_ones() as usize;
                    let mut is_short = _mm256_cmpeq_epi8(values, short[0]);
                    for target in &short[1..] {
                        is_short = _mm256_or_si256(is_short, _mm256_cmpeq_epi8(values, *target));
                    }
                    short_ctrl += _mm256_movemask_epi8(is_short).count_ones() as usize;
                }
            }
            quote_bs + short_ctrl + (ctrl - short_ctrl) * 5
        }
    };
    vector + json_escape_extra_scalar(remainder)
}

#[cfg(target_arch = "aarch64")]
unsafe fn json_escape_extra_neon(bytes: &[u8]) -> usize {
    use std::arch::aarch64::*;
    let (blocks, remainder) = bytes.as_chunks::<16>();
    let vector = {
        // SAFETY: NEON is part of the aarch64 baseline. `as_chunks::<16>()`
        // yields arrays of exactly 16 bytes, so every load stays in bounds, and
        // the remainder is counted scalarly outside this block.
        unsafe {
            let quote = vdupq_n_u8(b'"');
            let backslash = vdupq_n_u8(b'\\');
            let ctrl_limit = vdupq_n_u8(0x20);
            let short = [
                vdupq_n_u8(0x08),
                vdupq_n_u8(0x09),
                vdupq_n_u8(0x0a),
                vdupq_n_u8(0x0c),
                vdupq_n_u8(0x0d),
            ];
            let mut quote_bs = 0usize;
            let mut ctrl = 0usize;
            let mut short_ctrl = 0usize;
            for block in blocks {
                let values = vld1q_u8(block.as_ptr());
                let is_quote_bs = vorrq_u8(vceqq_u8(values, quote), vceqq_u8(values, backslash));
                let is_ctrl = vcltq_u8(values, ctrl_limit);
                if vmaxvq_u8(vorrq_u8(is_quote_bs, is_ctrl)) == 0 {
                    continue;
                }
                quote_bs += vaddvq_u8(vshrq_n_u8::<7>(is_quote_bs)) as usize;
                if vmaxvq_u8(is_ctrl) != 0 {
                    ctrl += vaddvq_u8(vshrq_n_u8::<7>(is_ctrl)) as usize;
                    let mut is_short = vceqq_u8(values, short[0]);
                    for target in &short[1..] {
                        is_short = vorrq_u8(is_short, vceqq_u8(values, *target));
                    }
                    short_ctrl += vaddvq_u8(vshrq_n_u8::<7>(is_short)) as usize;
                }
            }
            quote_bs + short_ctrl + (ctrl - short_ctrl) * 5
        }
    };
    vector + json_escape_extra_scalar(remainder)
}

/// The vector path selected for `bytes` on this CPU, or `None` where no SIMD
/// path applies, so parity tests can exercise each detected ISA path directly.
#[cfg(test)]
pub(crate) fn json_escape_extra_vector(bytes: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            Some({
                // SAFETY: AVX2 was just detected at runtime; the callee only
                // reads inside `bytes` with unaligned loads.
                unsafe { json_escape_extra_avx2(bytes) }
            })
        } else {
            Some({
                // SAFETY: SSE2 is guaranteed on x86_64; the callee only reads
                // inside `bytes` with unaligned loads.
                unsafe { json_escape_extra_sse2(bytes) }
            })
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        Some({
            // SAFETY: NEON is part of the aarch64 baseline; the callee only
            // reads inside `bytes` with unaligned loads.
            unsafe { json_escape_extra_neon(bytes) }
        })
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = bytes;
        None
    }
}

/// Find the first CSV special byte: `delim`, `b'"'`, `b'\n'`, or `b'\r'`.
pub(crate) fn find_csv_special(bytes: &[u8], delim: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::is_x86_feature_detected!("avx2") {
            return {
                // SAFETY: AVX2 was just detected at runtime. The callee only
                // reads inside `bytes` with unaligned loads and scans the tail
                // with SWAR.
                unsafe { find_csv_special_avx2(bytes, delim) }
            };
        }
        if bytes.len() >= 16 {
            return {
                // SAFETY: SSE2 is guaranteed on x86_64. The callee only reads
                // inside `bytes` with unaligned loads and scans the tail with
                // SWAR.
                unsafe { find_csv_special_sse2(bytes, delim) }
            };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 {
            return {
                // SAFETY: NEON is guaranteed on aarch64. The callee only reads
                // inside `bytes` with unaligned loads and scans the tail with
                // SWAR.
                unsafe { find_csv_special_neon(bytes, delim) }
            };
        }
    }
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        if bytes.len() >= 16 && riscv_has_vector_extension() {
            return {
                // SAFETY: `riscv_has_vector_extension()` confirmed the RVV
                // extension at runtime and `target_feature = "v"` is enabled
                // for this build. The callee only reads within `bytes`.
                unsafe { find_csv_special_rvv(bytes, delim) }
            };
        }
    }
    find_csv_special_swar(bytes, delim)
}

fn find_csv_special_swar(bytes: &[u8], delim: u8) -> Option<usize> {
    let delim_word = SWAR_LO.wrapping_mul(u64::from(delim));
    const QUOTE: u64 = SWAR_LO * b'"' as u64;
    const LF: u64 = SWAR_LO * b'\n' as u64;
    const CR: u64 = SWAR_LO * b'\r' as u64;
    let (blocks, remainder) = bytes.as_chunks::<8>();
    for (index, block) in blocks.iter().enumerate() {
        let word = u64::from_le_bytes(*block);
        if has_zero_byte(word ^ delim_word)
            || has_zero_byte(word ^ QUOTE)
            || has_zero_byte(word ^ LF)
            || has_zero_byte(word ^ CR)
        {
            return block
                .iter()
                .position(|&byte| is_csv_special(byte, delim))
                .map(|pos| index * 8 + pos);
        }
    }
    let base = blocks.len() * 8;
    remainder
        .iter()
        .position(|&byte| is_csv_special(byte, delim))
        .map(|pos| base + pos)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn find_csv_special_sse2(bytes: &[u8], delim: u8) -> Option<usize> {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks::<16>();
    let found = {
        // SAFETY: the caller guarantees SSE2 is available. `as_chunks::<16>()`
        // yields arrays of exactly 16 bytes, so every unaligned load stays in
        // bounds.
        unsafe {
            let d = _mm_set1_epi8(delim as i8);
            let q = _mm_set1_epi8(b'"' as i8);
            let lf = _mm_set1_epi8(b'\n' as i8);
            let cr = _mm_set1_epi8(b'\r' as i8);
            let mut hit_pos = None;
            for (index, block) in blocks.iter().enumerate() {
                let values = _mm_loadu_si128(block.as_ptr().cast::<__m128i>());
                let hit = _mm_or_si128(
                    _mm_or_si128(_mm_cmpeq_epi8(values, d), _mm_cmpeq_epi8(values, q)),
                    _mm_or_si128(_mm_cmpeq_epi8(values, lf), _mm_cmpeq_epi8(values, cr)),
                );
                let mask = _mm_movemask_epi8(hit);
                if mask != 0 {
                    hit_pos = Some(index * 16 + mask.trailing_zeros() as usize);
                    break;
                }
            }
            hit_pos
        }
    };
    found.or_else(|| find_csv_special_swar(remainder, delim).map(|pos| blocks.len() * 16 + pos))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_csv_special_avx2(bytes: &[u8], delim: u8) -> Option<usize> {
    use std::arch::x86_64::*;
    let (blocks, remainder) = bytes.as_chunks::<32>();
    let found = {
        // SAFETY: the caller guarantees AVX2 is available. `as_chunks::<32>()`
        // yields arrays of exactly 32 bytes, so every unaligned load stays in
        // bounds.
        unsafe {
            let d = _mm256_set1_epi8(delim as i8);
            let q = _mm256_set1_epi8(b'"' as i8);
            let lf = _mm256_set1_epi8(b'\n' as i8);
            let cr = _mm256_set1_epi8(b'\r' as i8);
            let mut hit_pos = None;
            for (index, block) in blocks.iter().enumerate() {
                let values = _mm256_loadu_si256(block.as_ptr().cast::<__m256i>());
                let hit = _mm256_or_si256(
                    _mm256_or_si256(_mm256_cmpeq_epi8(values, d), _mm256_cmpeq_epi8(values, q)),
                    _mm256_or_si256(_mm256_cmpeq_epi8(values, lf), _mm256_cmpeq_epi8(values, cr)),
                );
                let mask = _mm256_movemask_epi8(hit);
                if mask != 0 {
                    hit_pos = Some(index * 32 + mask.trailing_zeros() as usize);
                    break;
                }
            }
            hit_pos
        }
    };
    found.or_else(|| find_csv_special_swar(remainder, delim).map(|pos| blocks.len() * 32 + pos))
}

#[cfg(target_arch = "aarch64")]
unsafe fn find_csv_special_neon(bytes: &[u8], delim: u8) -> Option<usize> {
    use std::arch::aarch64::*;
    let (blocks, remainder) = bytes.as_chunks::<16>();
    let found = {
        // SAFETY: NEON is part of the aarch64 baseline. `as_chunks::<16>()`
        // yields arrays of exactly 16 bytes, so every load stays in bounds.
        unsafe {
            let d = vdupq_n_u8(delim);
            let q = vdupq_n_u8(b'"');
            let lf = vdupq_n_u8(b'\n');
            let cr = vdupq_n_u8(b'\r');
            let mut hit_pos = None;
            for (index, block) in blocks.iter().enumerate() {
                let values = vld1q_u8(block.as_ptr());
                let hit = vorrq_u8(
                    vorrq_u8(vceqq_u8(values, d), vceqq_u8(values, q)),
                    vorrq_u8(vceqq_u8(values, lf), vceqq_u8(values, cr)),
                );
                if vmaxvq_u8(hit) != 0 {
                    hit_pos = block
                        .iter()
                        .position(|&byte| is_csv_special(byte, delim))
                        .map(|pos| index * 16 + pos);
                    break;
                }
            }
            hit_pos
        }
    };
    found.or_else(|| find_csv_special_swar(remainder, delim).map(|pos| blocks.len() * 16 + pos))
}

/// RVV CSV special-byte scan entry point for `riscv64` builds compiled with
/// `target_feature = "v"`. Currently delegates to the verified SWAR kernel.
///
/// # Safety
/// Callers must ensure the RISC-V `V` extension is available at runtime.
#[cfg(all(target_arch = "riscv64", target_feature = "v"))]
unsafe fn find_csv_special_rvv(bytes: &[u8], delim: u8) -> Option<usize> {
    find_csv_special_swar(bytes, delim)
}

/// Find the first byte that belongs to `set`.
pub(crate) fn find_any(input: &[u8], set: &[u8]) -> Option<usize> {
    match set {
        [] => None,
        [one] => memchr::memchr(*one, input),
        [one, two] => memchr::memchr2(*one, *two, input),
        [one, two, three] => memchr::memchr3(*one, *two, *three, input),
        [one, two, three, four] => {
            let first = memchr::memchr2(*one, *two, input);
            let second = memchr::memchr2(*three, *four, input);
            match (first, second) {
                (Some(left), Some(right)) => Some(left.min(right)),
                (Some(position), None) | (None, Some(position)) => Some(position),
                (None, None) => None,
            }
        }
        _ => input.iter().position(|byte| set.contains(byte)),
    }
}

/// Bytes that CSV and text fields reject outside quoting: C0 controls other
/// than TAB, and DEL.
#[inline]
fn is_unsupported_control(byte: u8) -> bool {
    (byte < 0x20 && byte != b'\t') || byte == 0x7f
}

/// Find the first byte that is an unsupported control (see
/// [`is_unsupported_control`]). Each 32-byte block is reduced without an
/// early exit so the compiler can vectorise the test; the position is only
/// resolved in a block that contains a hit.
pub(crate) fn find_unsupported_control(input: &[u8]) -> Option<usize> {
    const LANES: usize = 32;
    let (blocks, rest) = input.as_chunks::<LANES>();
    for (index, block) in blocks.iter().enumerate() {
        let mut hit = 0u8;
        for &byte in block {
            hit |= u8::from(is_unsupported_control(byte));
        }
        if hit != 0 {
            return block
                .iter()
                .position(|&byte| is_unsupported_control(byte))
                .map(|position| index * LANES + position);
        }
    }
    let base = blocks.len() * LANES;
    rest.iter()
        .position(|&byte| is_unsupported_control(byte))
        .map(|position| base + position)
}

/// Per-ISA wrappers exposed only in test builds for direct scalar-vs-SIMD
/// parity checks and microbenchmarks.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod isa_hooks {
    /// Portable test hook for the Linux `AT_HWCAP` bit check used on `riscv64`.
    pub(crate) const fn riscv_hwcap_has_v(hwcap: usize) -> bool {
        super::riscv_hwcap_has_v(hwcap)
    }

    pub(crate) fn find_json_escape_swar(bytes: &[u8]) -> Option<usize> {
        super::find_json_escape_swar(bytes)
    }

    pub(crate) fn find_csv_special_swar(bytes: &[u8], delim: u8) -> Option<usize> {
        super::find_csv_special_swar(bytes, delim)
    }

    pub(crate) fn is_ascii_fast_swar(bytes: &[u8]) -> bool {
        super::is_ascii_fast_swar(bytes)
    }

    pub(crate) fn to_ascii_lower_swar(bytes: &mut [u8]) {
        super::to_ascii_lower_swar(bytes);
    }

    pub(crate) fn to_ascii_upper_swar(bytes: &mut [u8]) {
        super::to_ascii_upper_swar(bytes);
    }

    pub(crate) fn json_escape_extra_scalar(bytes: &[u8]) -> usize {
        super::json_escape_extra_scalar(bytes)
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn find_json_escape_sse2(bytes: &[u8]) -> Option<usize> {
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe { super::find_json_escape_sse2(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn find_json_escape_avx2(bytes: &[u8]) -> Option<Option<usize>> {
        if std::is_x86_feature_detected!("avx2") {
            Some({
                // SAFETY: AVX2 was just detected at runtime.
                unsafe { super::find_json_escape_avx2(bytes) }
            })
        } else {
            None
        }
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn find_json_escape_neon(bytes: &[u8]) -> Option<usize> {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe { super::find_json_escape_neon(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn find_csv_special_sse2(bytes: &[u8], delim: u8) -> Option<usize> {
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe { super::find_csv_special_sse2(bytes, delim) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn find_csv_special_avx2(bytes: &[u8], delim: u8) -> Option<Option<usize>> {
        if std::is_x86_feature_detected!("avx2") {
            Some({
                // SAFETY: AVX2 was just detected at runtime.
                unsafe { super::find_csv_special_avx2(bytes, delim) }
            })
        } else {
            None
        }
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn find_csv_special_neon(bytes: &[u8], delim: u8) -> Option<usize> {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe { super::find_csv_special_neon(bytes, delim) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn is_ascii_fast_sse2(bytes: &[u8]) -> bool {
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe { super::is_ascii_fast_sse2(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn is_ascii_fast_avx2(bytes: &[u8]) -> Option<bool> {
        if std::is_x86_feature_detected!("avx2") {
            Some({
                // SAFETY: AVX2 was just detected at runtime.
                unsafe { super::is_ascii_fast_avx2(bytes) }
            })
        } else {
            None
        }
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn is_ascii_fast_neon(bytes: &[u8]) -> bool {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe { super::is_ascii_fast_neon(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn to_ascii_lower_sse2(bytes: &mut [u8]) {
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe { super::to_ascii_lower_sse2(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn to_ascii_lower_avx2(bytes: &mut [u8]) -> bool {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected at runtime.
            unsafe { super::to_ascii_lower_avx2(bytes) };
            true
        } else {
            false
        }
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn to_ascii_lower_neon(bytes: &mut [u8]) {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe { super::to_ascii_lower_neon(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn to_ascii_upper_sse2(bytes: &mut [u8]) {
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe { super::to_ascii_upper_sse2(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn to_ascii_upper_avx2(bytes: &mut [u8]) -> bool {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected at runtime.
            unsafe { super::to_ascii_upper_avx2(bytes) };
            true
        } else {
            false
        }
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn to_ascii_upper_neon(bytes: &mut [u8]) {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe { super::to_ascii_upper_neon(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn json_escape_extra_sse2(bytes: &[u8]) -> usize {
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe { super::json_escape_extra_sse2(bytes) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn json_escape_extra_avx2(bytes: &[u8]) -> Option<usize> {
        if std::is_x86_feature_detected!("avx2") {
            Some({
                // SAFETY: AVX2 was just detected at runtime.
                unsafe { super::json_escape_extra_avx2(bytes) }
            })
        } else {
            None
        }
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn json_escape_extra_neon(bytes: &[u8]) -> usize {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe { super::json_escape_extra_neon(bytes) }
    }

    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    pub(crate) fn find_json_escape_rvv(bytes: &[u8]) -> Option<usize> {
        // SAFETY: `target_feature = "v"` is enabled; callers under RVV tests
        // must only invoke this hook on V-capable CPUs or emulators.
        unsafe { super::find_json_escape_rvv(bytes) }
    }

    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    pub(crate) fn find_csv_special_rvv(bytes: &[u8], delim: u8) -> Option<usize> {
        // SAFETY: `target_feature = "v"` is enabled; callers under RVV tests
        // must only invoke this hook on V-capable CPUs or emulators.
        unsafe { super::find_csv_special_rvv(bytes, delim) }
    }

    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    pub(crate) fn is_ascii_fast_rvv(bytes: &[u8]) -> bool {
        // SAFETY: `target_feature = "v"` is enabled; callers under RVV tests
        // must only invoke this hook on V-capable CPUs or emulators.
        unsafe { super::is_ascii_fast_rvv(bytes) }
    }

    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    pub(crate) fn to_ascii_lower_rvv(bytes: &mut [u8]) {
        // SAFETY: `target_feature = "v"` is enabled; callers under RVV tests
        // must only invoke this hook on V-capable CPUs or emulators.
        unsafe { super::to_ascii_lower_rvv(bytes) }
    }

    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    pub(crate) fn to_ascii_upper_rvv(bytes: &mut [u8]) {
        // SAFETY: `target_feature = "v"` is enabled; callers under RVV tests
        // must only invoke this hook on V-capable CPUs or emulators.
        unsafe { super::to_ascii_upper_rvv(bytes) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic generator for test inputs (xorshift64).
    fn next_random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// Bytes weighted toward the values the kernels classify differently.
    fn interesting_byte(random: u64) -> u8 {
        const SPECIAL: [u8; 12] = [
            b'\n', b'\r', b'\t', b',', b'"', 0x00, 0x1f, 0x20, 0x7e, 0x7f, 0x80, 0xff,
        ];
        if random.is_multiple_of(3) {
            SPECIAL[(random as usize >> 2) % SPECIAL.len()]
        } else {
            (random >> 8) as u8
        }
    }

    fn reference_position(input: &[u8], predicate: impl Fn(u8) -> bool) -> Option<usize> {
        input.iter().position(|&byte| predicate(byte))
    }

    #[test]
    fn byte_searches_match_reference_at_all_offsets_and_lengths() {
        for offset in 0..=63 {
            for length in 0..=257 {
                let backing = (0..length + offset)
                    .map(|index| (index & 0xff) as u8)
                    .collect::<Vec<_>>();
                let input = &backing[offset..];
                for set in [&b""[..], b",", b",\"", b",\"\r", b",\"\r\n", b",\"\r\n\t"] {
                    let expected = input.iter().position(|byte| set.contains(byte));
                    assert_eq!(find_any(input, set), expected);
                }
                assert_eq!(
                    find_csv_special(input, b','),
                    reference_position(input, |b| is_csv_special(b, b','))
                );
                assert_eq!(
                    find_json_escape(input),
                    reference_position(input, is_json_escape)
                );
                assert_eq!(is_ascii_fast(input), input.iter().all(|&byte| byte < 0x80));
                assert_eq!(
                    count_newlines(input),
                    input.iter().filter(|&&byte| byte == b'\n').count()
                );
            }
        }
    }

    #[test]
    fn unsupported_control_matches_reference_for_every_byte_value() {
        for offset in 0..=63 {
            for length in 0..=130 {
                for value in 0..=255u8 {
                    let mut backing = vec![b'a'; length + offset];
                    if length > 0 {
                        backing[offset + length / 2] = value;
                        backing[offset + length - 1] = value;
                    }
                    let input = &backing[offset..];
                    assert_eq!(
                        find_unsupported_control(input),
                        reference_position(input, is_unsupported_control),
                        "offset {offset} length {length} value {value}"
                    );
                }
            }
        }
    }

    #[test]
    fn unsupported_control_allows_tab_and_bytes_above_del() {
        let allowed: Vec<u8> = (0x20..=0x7e).chain(*b"\t").chain(0x80..=0xff).collect();
        for offset in 0..=63 {
            for length in 0..=130 {
                let backing: Vec<u8> = allowed
                    .iter()
                    .cycle()
                    .take(length + offset)
                    .copied()
                    .collect();
                assert_eq!(find_unsupported_control(&backing[offset..]), None);
            }
        }
    }

    #[test]
    fn random_inputs_match_reference_kernels() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for length in 0..=130 {
            for offset in 0..=63 {
                for _ in 0..4 {
                    let backing: Vec<u8> = (0..length + offset)
                        .map(|_| interesting_byte(next_random(&mut state)))
                        .collect();
                    let input = &backing[offset..];
                    assert_eq!(
                        find_unsupported_control(input),
                        reference_position(input, is_unsupported_control)
                    );
                    assert_eq!(
                        find_any(input, b",\"\r\n"),
                        reference_position(input, |byte| matches!(
                            byte,
                            b',' | b'"' | b'\r' | b'\n'
                        ))
                    );
                    assert_eq!(
                        find_csv_special(input, b','),
                        reference_position(input, |byte| is_csv_special(byte, b','))
                    );
                    assert_eq!(
                        find_json_escape(input),
                        reference_position(input, is_json_escape)
                    );
                    assert_eq!(is_ascii_fast(input), input.iter().all(|&byte| byte < 0x80));
                    assert_eq!(
                        count_newlines(input),
                        input.iter().filter(|&&byte| byte == b'\n').count()
                    );
                }
            }
        }
    }

    #[test]
    fn kernels_handle_multibyte_utf8_across_block_boundaries() {
        let pieces = ["é", "日本語", "😀", "\n", "\r\n", "a", "Ω\n"];
        for prefix in 0..=40usize {
            for piece_count in 0..=24 {
                let text: String = pieces.iter().copied().cycle().take(piece_count).collect();
                // Shift the multi-byte text by `prefix` ASCII bytes so block
                // boundaries land inside UTF-8 sequences at every position.
                let mut backing = vec![b'x'; prefix];
                backing.extend_from_slice(text.as_bytes());
                let input = &backing[..];
                let newlines = text.chars().filter(|&character| character == '\n').count();
                assert_eq!(count_newlines(input), newlines);
                // The text holds LF and CR, which are unsupported controls here;
                // the multi-byte sequences themselves (all >= 0x80) must not hit.
                assert_eq!(
                    find_unsupported_control(input),
                    reference_position(input, is_unsupported_control)
                );
                assert!(input
                    .iter()
                    .filter(|&&byte| byte >= 0x80)
                    .all(|&byte| !is_unsupported_control(byte)));
                let tail = &input[prefix..];
                assert_eq!(
                    find_any(tail, b",\"\r\n"),
                    reference_position(tail, |byte| matches!(byte, b',' | b'"' | b'\r' | b'\n'))
                );
                assert_eq!(
                    find_csv_special(tail, b','),
                    reference_position(tail, |byte| is_csv_special(byte, b','))
                );
                assert_eq!(
                    find_json_escape(tail),
                    reference_position(tail, is_json_escape)
                );
                assert_eq!(is_ascii_fast(tail), tail.iter().all(|&byte| byte < 0x80));
            }
        }
    }

    #[test]
    fn ascii_case_matches_reference_at_all_offsets_and_lengths() {
        // Every ASCII byte value appears; the backing buffer is ASCII so each
        // offset is a character boundary.
        for offset in 0..=63 {
            for length in 0..=257 {
                let backing: String = (0..length + offset)
                    .map(|index| char::from((index % 128) as u8))
                    .collect();
                let input = &backing[offset..];
                assert_eq!(ascii_case_string(input, true), input.to_uppercase());
                assert_eq!(ascii_case_string(input, false), input.to_lowercase());
            }
        }
    }

    #[test]
    fn ascii_case_leaves_non_ascii_characters_unchanged() {
        let pieces = ["é", "ß", "Σ", "İ", "日本語", "😀", "aZ", "\n", "Ω"];
        for piece_count in 0..=24 {
            let text: String = pieces.iter().copied().cycle().take(piece_count).collect();
            let upper_reference: String = text
                .chars()
                .map(|character| {
                    if character.is_ascii() {
                        character.to_ascii_uppercase()
                    } else {
                        character
                    }
                })
                .collect();
            let lower_reference: String = text
                .chars()
                .map(|character| {
                    if character.is_ascii() {
                        character.to_ascii_lowercase()
                    } else {
                        character
                    }
                })
                .collect();
            assert_eq!(ascii_case_string(&text, true), upper_reference);
            assert_eq!(ascii_case_string(&text, false), lower_reference);
        }
    }

    #[test]
    #[ignore = "scalar byte kernel microbenchmark"]
    fn scalar_case_kernel_reports_mb_per_second() {
        fn measure(label: &str, input: &[u8], mapping: impl Fn(&u8) -> u8) {
            let mut output = Vec::with_capacity(input.len());
            let started = std::time::Instant::now();
            for _ in 0..256 {
                output.clear();
                output.extend(std::hint::black_box(input).iter().map(&mapping));
                std::hint::black_box(&output);
            }
            let mb_per_second =
                (input.len() as f64 * 256.0 / 1_000_000.0) / started.elapsed().as_secs_f64();
            eprintln!("{label}: {mb_per_second:.1} MB/s");
        }
        let input = vec![b'a'; 4 * 1024 * 1024];
        measure("scalar upper", &input, u8::to_ascii_uppercase);
        measure("scalar lower", &input, u8::to_ascii_lowercase);
    }
}
