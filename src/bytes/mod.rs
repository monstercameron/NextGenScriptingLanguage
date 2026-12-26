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

/// 64-bit classification masks produced by simdjson stage 1 for a block of up
/// to 64 JSON bytes. Bit `i` corresponds to byte `i` of the block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct JsonStructuralMasks {
    /// Positions of `b'"'`.
    pub(crate) quote: u64,
    /// Positions of `b'\\'`.
    pub(crate) backslash: u64,
    /// Positions of `{`, `}`, `[`, `]`, `:`, and `,`.
    pub(crate) op: u64,
    /// Positions of JSON whitespace (`' '`, `'\t'`, `'\n'`, `'\r'`).
    pub(crate) whitespace: u64,
}

/// Carry-less prefix XOR over `bits` (equivalent to `CLMUL(bits, !0)`),
/// turning paired quote bit positions into an `in_string` bitmask where the
/// opening quote and interior bytes are `1` and the closing quote and exterior
/// bytes are `0`.
#[allow(dead_code)]
#[inline]
pub(crate) const fn prefix_xor(bits: u64) -> u64 {
    let mut x = bits;
    x ^= x << 1;
    x ^= x << 2;
    x ^= x << 4;
    x ^= x << 8;
    x ^= x << 16;
    x ^= x << 32;
    x
}

/// Branchless simdjson stage-1 escaped-byte mask for a 64-byte block.
///
/// Given the backslash bitmask `backslash` and the carry-in `prev_escaped`
/// (`0` or `1`, indicating whether byte `0` follows an odd run of backslashes
/// at the end of the preceding block), returns `(escaped, next_prev_escaped)`
/// where bit `i` of `escaped` is `1` iff byte `i` (including escaped
/// backslashes) immediately follows an odd run of unescaped backslashes.
#[allow(dead_code)]
#[inline]
pub(crate) fn json_escaped_mask(backslash: u64, prev_escaped: u64) -> (u64, u64) {
    const EVEN_BITS: u64 = 0x5555_5555_5555_5555;
    const ODD_BITS: u64 = 0xAAAA_AAAA_AAAA_AAAA;
    let bs_bits = backslash & !prev_escaped;
    let start_edges = bs_bits & !(bs_bits << 1);
    let even_starts = start_edges & EVEN_BITS;
    let odd_starts = start_edges & ODD_BITS;
    let even_carries = bs_bits.wrapping_add(even_starts);
    let (odd_carries, odd_overflow) = bs_bits.overflowing_add(odd_starts);
    let escaped_even = (even_carries ^ bs_bits) & ODD_BITS;
    let escaped_odd = (odd_carries ^ bs_bits) & EVEN_BITS;
    let escaped = escaped_even | escaped_odd | prev_escaped;
    (escaped, u64::from(odd_overflow))
}

/// Carry-free per-byte zero check: bit `8*i + 7` is `1` iff byte `i` of `x`
/// is `0x00`. Unlike `x.wrapping_sub(SWAR_LO) & !x & SWAR_HI`, no borrow ever
/// crosses a byte boundary.
#[inline]
fn swar_zero_byte_msbs(x: u64) -> u64 {
    const LO7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    !(((x & LO7).wrapping_add(LO7)) | x) & SWAR_HI
}

/// Pack the MSB of each byte in `msbs` into the low 8 bits without collisions.
#[inline]
fn pack_msbs_u64(msbs: u64) -> u64 {
    if msbs == 0 {
        return 0;
    }
    let mut m = msbs >> 7;
    m = (m | (m >> 7)) & 0x0003_0003_0003_0003;
    m = (m | (m >> 14)) & 0x0000_000f_0000_000f;
    (m | (m >> 28)) & 0xff
}

/// Classify up to 64 bytes of JSON input into 64-bit structural character masks
/// using the fastest SIMD/SWAR kernel available at runtime.
#[allow(dead_code)]
pub(crate) fn json_classify_block64(bytes: &[u8]) -> JsonStructuralMasks {
    debug_assert!(bytes.len() <= 64);
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() == 64 {
            let block: &[u8; 64] = bytes.try_into().expect("checked length 64");
            if std::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 was just detected at runtime; `block` has
                // exactly 64 bytes so both unaligned 32-byte loads stay in
                // bounds.
                return unsafe { json_classify_block64_avx2(block) };
            }
            // SAFETY: SSE2 is guaranteed on x86_64; `block` has exactly 64
            // bytes so all four unaligned 16-byte loads stay in bounds.
            return unsafe { json_classify_block64_sse2(block) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() == 64 {
            let block: &[u8; 64] = bytes.try_into().expect("checked length 64");
            // SAFETY: NEON is guaranteed on aarch64; `block` has exactly 64
            // bytes so all four 16-byte loads stay in bounds.
            return unsafe { json_classify_block64_neon(block) };
        }
    }
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        if bytes.len() == 64 && riscv_has_vector_extension() {
            let block: &[u8; 64] = bytes.try_into().expect("checked length 64");
            // SAFETY: `riscv_has_vector_extension()` confirmed the RVV
            // extension at runtime and `target_feature = "v"` is enabled.
            return unsafe { json_classify_block64_rvv(block) };
        }
    }
    json_classify_block64_swar(bytes)
}

fn json_classify_block64_swar(bytes: &[u8]) -> JsonStructuralMasks {
    debug_assert!(bytes.len() <= 64);
    const QUOTE: u64 = SWAR_LO * b'"' as u64;
    const BACKSLASH: u64 = SWAR_LO * b'\\' as u64;
    const COMMA: u64 = SWAR_LO * b',' as u64;
    const COLON: u64 = SWAR_LO * b':' as u64;
    const OPEN_PAIR: u64 = SWAR_LO * b'[' as u64;
    const CLOSE_PAIR: u64 = SWAR_LO * b']' as u64;
    const SPACE: u64 = SWAR_LO * b' ' as u64;
    const TAB: u64 = SWAR_LO * b'\t' as u64;
    const LF: u64 = SWAR_LO * b'\n' as u64;
    const CR: u64 = SWAR_LO * b'\r' as u64;
    const CLEAR_BIT5: u64 = SWAR_LO * 0xdf;

    let mut out = JsonStructuralMasks::default();
    let (blocks, remainder) = bytes.as_chunks::<8>();
    for (index, block) in blocks.iter().enumerate() {
        let word = u64::from_le_bytes(*block);
        let shift = index * 8;
        let masked_pair = word & CLEAR_BIT5;
        let quote = swar_zero_byte_msbs(word ^ QUOTE);
        let backslash = swar_zero_byte_msbs(word ^ BACKSLASH);
        let op = swar_zero_byte_msbs(word ^ COMMA)
            | swar_zero_byte_msbs(word ^ COLON)
            | swar_zero_byte_msbs(masked_pair ^ OPEN_PAIR)
            | swar_zero_byte_msbs(masked_pair ^ CLOSE_PAIR);
        let ws = swar_zero_byte_msbs(word ^ SPACE)
            | swar_zero_byte_msbs(word ^ TAB)
            | swar_zero_byte_msbs(word ^ LF)
            | swar_zero_byte_msbs(word ^ CR);
        out.quote |= pack_msbs_u64(quote) << shift;
        out.backslash |= pack_msbs_u64(backslash) << shift;
        out.op |= pack_msbs_u64(op) << shift;
        out.whitespace |= pack_msbs_u64(ws) << shift;
    }
    let base = blocks.len() * 8;
    for (offset, &byte) in remainder.iter().enumerate() {
        let bit = 1u64 << (base + offset);
        match byte {
            b'"' => out.quote |= bit,
            b'\\' => out.backslash |= bit,
            b'{' | b'}' | b'[' | b']' | b':' | b',' => out.op |= bit,
            b' ' | b'\t' | b'\n' | b'\r' => out.whitespace |= bit,
            _ => {}
        }
    }
    out
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn json_classify_block64_sse2(block: &[u8; 64]) -> JsonStructuralMasks {
    use std::arch::x86_64::*;
    // SAFETY: the caller guarantees SSE2 is available and `block` holds
    // exactly 64 bytes, so all four unaligned 16-byte loads stay in bounds.
    unsafe {
        let quote_v = _mm_set1_epi8(b'"' as i8);
        let bs_v = _mm_set1_epi8(b'\\' as i8);
        let comma_v = _mm_set1_epi8(b',' as i8);
        let colon_v = _mm_set1_epi8(b':' as i8);
        let open_v = _mm_set1_epi8(b'[' as i8);
        let close_v = _mm_set1_epi8(b']' as i8);
        let clear_bit5 = _mm_set1_epi8(0xdfu8 as i8);
        let space_v = _mm_set1_epi8(b' ' as i8);
        let tab_v = _mm_set1_epi8(b'\t' as i8);
        let lf_v = _mm_set1_epi8(b'\n' as i8);
        let cr_v = _mm_set1_epi8(b'\r' as i8);

        let mut out = JsonStructuralMasks::default();
        let ptr = block.as_ptr();
        for i in 0..4usize {
            let v = _mm_loadu_si128(ptr.add(i * 16).cast::<__m128i>());
            let pair = _mm_and_si128(v, clear_bit5);
            let q = _mm_cmpeq_epi8(v, quote_v);
            let bs = _mm_cmpeq_epi8(v, bs_v);
            let op = _mm_or_si128(
                _mm_or_si128(_mm_cmpeq_epi8(v, comma_v), _mm_cmpeq_epi8(v, colon_v)),
                _mm_or_si128(_mm_cmpeq_epi8(pair, open_v), _mm_cmpeq_epi8(pair, close_v)),
            );
            let ws = _mm_or_si128(
                _mm_or_si128(_mm_cmpeq_epi8(v, space_v), _mm_cmpeq_epi8(v, tab_v)),
                _mm_or_si128(_mm_cmpeq_epi8(v, lf_v), _mm_cmpeq_epi8(v, cr_v)),
            );
            let shift = i * 16;
            out.quote |= (_mm_movemask_epi8(q) as u16 as u64) << shift;
            out.backslash |= (_mm_movemask_epi8(bs) as u16 as u64) << shift;
            out.op |= (_mm_movemask_epi8(op) as u16 as u64) << shift;
            out.whitespace |= (_mm_movemask_epi8(ws) as u16 as u64) << shift;
        }
        out
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn json_classify_block64_avx2(block: &[u8; 64]) -> JsonStructuralMasks {
    use std::arch::x86_64::*;
    // SAFETY: the caller guarantees AVX2 is available and `block` holds
    // exactly 64 bytes, so both unaligned 32-byte loads stay in bounds.
    unsafe {
        // Split-nibble LUT (simdjson stage 1):
        //   0x01: ','       (0x2c)
        //   0x02: ':'       (0x3a)
        //   0x04: '[' / '{' (0x5b, 0x7b)
        //   0x08: ']' / '}' (0x5d, 0x7d)
        //   0x10: ' '       (0x20)
        //   0x20: \t \n \r  (0x09, 0x0a, 0x0d)
        let lo_lut = _mm256_setr_epi8(
            0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x22, 0x04, 0x01, 0x28,
            0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x22, 0x04,
            0x01, 0x28, 0x00, 0x00,
        );
        let hi_lut = _mm256_setr_epi8(
            0x20, 0x00, 0x11, 0x02, 0x00, 0x0c, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x20, 0x00, 0x11, 0x02, 0x00, 0x0c, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        );
        let mask_0f = _mm256_set1_epi8(0x0f);
        let op_mask = _mm256_set1_epi8(0x0f);
        let ws_mask = _mm256_set1_epi8(0x30);
        let zero = _mm256_setzero_si256();
        let quote_v = _mm256_set1_epi8(b'"' as i8);
        let bs_v = _mm256_set1_epi8(b'\\' as i8);

        let v0 = _mm256_loadu_si256(block.as_ptr().cast::<__m256i>());
        let v1 = _mm256_loadu_si256(block.as_ptr().add(32).cast::<__m256i>());

        let c0 = _mm256_and_si256(
            _mm256_shuffle_epi8(lo_lut, _mm256_and_si256(v0, mask_0f)),
            _mm256_shuffle_epi8(hi_lut, _mm256_and_si256(_mm256_srli_epi16(v0, 4), mask_0f)),
        );
        let c1 = _mm256_and_si256(
            _mm256_shuffle_epi8(lo_lut, _mm256_and_si256(v1, mask_0f)),
            _mm256_shuffle_epi8(hi_lut, _mm256_and_si256(_mm256_srli_epi16(v1, 4), mask_0f)),
        );

        let q0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, quote_v)) as u32 as u64;
        let q1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, quote_v)) as u32 as u64;
        let bs0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, bs_v)) as u32 as u64;
        let bs1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, bs_v)) as u32 as u64;
        let op0 = _mm256_movemask_epi8(_mm256_cmpgt_epi8(_mm256_and_si256(c0, op_mask), zero))
            as u32 as u64;
        let op1 = _mm256_movemask_epi8(_mm256_cmpgt_epi8(_mm256_and_si256(c1, op_mask), zero))
            as u32 as u64;
        let ws0 = _mm256_movemask_epi8(_mm256_cmpgt_epi8(_mm256_and_si256(c0, ws_mask), zero))
            as u32 as u64;
        let ws1 = _mm256_movemask_epi8(_mm256_cmpgt_epi8(_mm256_and_si256(c1, ws_mask), zero))
            as u32 as u64;

        JsonStructuralMasks {
            quote: q0 | (q1 << 32),
            backslash: bs0 | (bs1 << 32),
            op: op0 | (op1 << 32),
            whitespace: ws0 | (ws1 << 32),
        }
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn json_classify_block64_neon(block: &[u8; 64]) -> JsonStructuralMasks {
    use std::arch::aarch64::*;
    // SAFETY: NEON is guaranteed on aarch64 and `block` holds exactly 64 bytes,
    // so all four 16-byte loads stay in bounds.
    unsafe {
        const LO_LUT: [u8; 16] = [
            0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x22, 0x04, 0x01, 0x28,
            0x00, 0x00,
        ];
        const HI_LUT: [u8; 16] = [
            0x20, 0x00, 0x11, 0x02, 0x00, 0x0c, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        const WEIGHTS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];

        let lo_lut = vld1q_u8(LO_LUT.as_ptr());
        let hi_lut = vld1q_u8(HI_LUT.as_ptr());
        let weights = vld1q_u8(WEIGHTS.as_ptr());
        let mask_0f = vdupq_n_u8(0x0f);
        let op_mask = vdupq_n_u8(0x0f);
        let ws_mask = vdupq_n_u8(0x30);
        let zero = vdupq_n_u8(0);
        let quote_v = vdupq_n_u8(b'"');
        let bs_v = vdupq_n_u8(b'\\');

        let pack = |v: uint8x16_t| -> u64 {
            let weighted = vandq_u8(v, weights);
            let lo = vaddv_u8(vget_low_u8(weighted)) as u64;
            let hi = vaddv_u8(vget_high_u8(weighted)) as u64;
            lo | (hi << 8)
        };

        let mut out = JsonStructuralMasks::default();
        let ptr = block.as_ptr();
        for i in 0..4usize {
            let v = vld1q_u8(ptr.add(i * 16));
            let cls = vandq_u8(
                vqtbl1q_u8(lo_lut, vandq_u8(v, mask_0f)),
                vqtbl1q_u8(hi_lut, vshrq_n_u8::<4>(v)),
            );
            let q = vceqq_u8(v, quote_v);
            let bs = vceqq_u8(v, bs_v);
            let op = vcgtq_u8(vandq_u8(cls, op_mask), zero);
            let ws = vcgtq_u8(vandq_u8(cls, ws_mask), zero);
            let shift = i * 16;
            out.quote |= pack(q) << shift;
            out.backslash |= pack(bs) << shift;
            out.op |= pack(op) << shift;
            out.whitespace |= pack(ws) << shift;
        }
        out
    }
}

/// RVV JSON structural classifier entry point for `riscv64` builds compiled
/// with `target_feature = "v"`. Currently delegates to the verified SWAR
/// kernel until inline RVV `asm!` loops are validated on hardware.
///
/// # Safety
/// Callers must ensure the RISC-V `V` extension is available at runtime.
#[cfg(all(target_arch = "riscv64", target_feature = "v"))]
unsafe fn json_classify_block64_rvv(block: &[u8; 64]) -> JsonStructuralMasks {
    json_classify_block64_swar(block)
}

/// Append the structural byte offsets of one classified 64-byte block into
/// `out`, updating the cross-block state `(prev_escaped, prev_in_string,
/// prev_ends_ws_or_op)`.
///
/// Emitted offsets include every `{`, `}`, `[`, `]`, `:`, `,` outside strings,
/// every unescaped opening `"` (string interior and closing quotes are
/// skipped), and the first byte of every non-string scalar token preceded by
/// whitespace or a structural operator.
#[inline]
fn emit_json_structurals(
    masks: JsonStructuralMasks,
    base: usize,
    valid_len: usize,
    prev_escaped: &mut u64,
    prev_in_string: &mut u64,
    prev_ends_ws_or_op: &mut u64,
    out: &mut Vec<u32>,
) {
    let (escaped, next_escaped) = json_escaped_mask(masks.backslash, *prev_escaped);
    let unescaped_quotes = masks.quote & !escaped;
    let in_string = prefix_xor(unescaped_quotes) ^ *prev_in_string;
    let quote_starts = unescaped_quotes & in_string;
    let ws_or_op = masks.whitespace | masks.op;
    let prev_ws_or_op = (ws_or_op << 1) | *prev_ends_ws_or_op;
    let scalar_starts = !masks.whitespace & !masks.op & !masks.quote & !in_string & prev_ws_or_op;
    let valid_mask = if valid_len == 64 {
        u64::MAX
    } else {
        (1u64 << valid_len) - 1
    };
    let mut bits = ((masks.op & !in_string) | quote_starts | scalar_starts) & valid_mask;
    while bits != 0 {
        let tz = bits.trailing_zeros();
        out.push((base as u32) + tz);
        bits &= bits - 1;
    }
    *prev_escaped = next_escaped;
    *prev_in_string = ((in_string as i64) >> 63) as u64;
    *prev_ends_ws_or_op = ws_or_op >> 63;
}

/// Build the simdjson stage-1 structural byte offset tape for `bytes` into
/// `out` (appending to whatever `out` holds; callers typically pass an empty
/// `Vec`).
///
/// Returns `true` if `bytes` ended inside an unclosed string literal.
///
/// # Panics
/// Panics if `bytes.len() > u32::MAX as usize`.
#[allow(dead_code)]
pub(crate) fn json_build_structural_index(bytes: &[u8], out: &mut Vec<u32>) -> bool {
    assert!(bytes.len() <= u32::MAX as usize);
    if bytes.is_empty() {
        return false;
    }
    let (chunks, tail) = bytes.as_chunks::<64>();
    let mut prev_escaped = 0u64;
    let mut prev_in_string = 0u64;
    let mut prev_ends_ws_or_op = 1u64;

    #[cfg(target_arch = "x86_64")]
    {
        if !chunks.is_empty() {
            if std::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 was just detected at runtime; `chunks` holds
                // contiguous 64-byte arrays.
                unsafe {
                    json_index_chunks_avx2(
                        chunks,
                        &mut prev_escaped,
                        &mut prev_in_string,
                        &mut prev_ends_ws_or_op,
                        out,
                    );
                }
            } else {
                // SAFETY: SSE2 is guaranteed on x86_64; `chunks` holds
                // contiguous 64-byte arrays.
                unsafe {
                    json_index_chunks_sse2(
                        chunks,
                        &mut prev_escaped,
                        &mut prev_in_string,
                        &mut prev_ends_ws_or_op,
                        out,
                    );
                }
            }
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if !chunks.is_empty() {
            // SAFETY: NEON is guaranteed on aarch64; `chunks` holds contiguous
            // 64-byte arrays.
            unsafe {
                json_index_chunks_neon(
                    chunks,
                    &mut prev_escaped,
                    &mut prev_in_string,
                    &mut prev_ends_ws_or_op,
                    out,
                );
            }
        }
    }
    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    {
        if !chunks.is_empty() {
            if riscv_has_vector_extension() {
                // SAFETY: `riscv_has_vector_extension()` confirmed RVV at
                // runtime and `target_feature = "v"` is enabled.
                unsafe {
                    json_index_chunks_rvv(
                        chunks,
                        &mut prev_escaped,
                        &mut prev_in_string,
                        &mut prev_ends_ws_or_op,
                        out,
                    );
                }
            } else {
                for (index, chunk) in chunks.iter().enumerate() {
                    let masks = json_classify_block64_swar(chunk);
                    emit_json_structurals(
                        masks,
                        index * 64,
                        64,
                        &mut prev_escaped,
                        &mut prev_in_string,
                        &mut prev_ends_ws_or_op,
                        out,
                    );
                }
            }
        }
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        all(target_arch = "riscv64", target_feature = "v")
    )))]
    {
        for (index, chunk) in chunks.iter().enumerate() {
            let masks = json_classify_block64_swar(chunk);
            emit_json_structurals(
                masks,
                index * 64,
                64,
                &mut prev_escaped,
                &mut prev_in_string,
                &mut prev_ends_ws_or_op,
                out,
            );
        }
    }

    if !tail.is_empty() {
        let masks = json_classify_block64_swar(tail);
        emit_json_structurals(
            masks,
            chunks.len() * 64,
            tail.len(),
            &mut prev_escaped,
            &mut prev_in_string,
            &mut prev_ends_ws_or_op,
            out,
        );
    }
    prev_in_string != 0
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn json_index_chunks_avx2(
    chunks: &[[u8; 64]],
    prev_escaped: &mut u64,
    prev_in_string: &mut u64,
    prev_ends_ws_or_op: &mut u64,
    out: &mut Vec<u32>,
) {
    for (index, chunk) in chunks.iter().enumerate() {
        // SAFETY: the caller guarantees AVX2 is available and each chunk is
        // exactly 64 bytes.
        let masks = unsafe { json_classify_block64_avx2(chunk) };
        emit_json_structurals(
            masks,
            index * 64,
            64,
            prev_escaped,
            prev_in_string,
            prev_ends_ws_or_op,
            out,
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn json_index_chunks_sse2(
    chunks: &[[u8; 64]],
    prev_escaped: &mut u64,
    prev_in_string: &mut u64,
    prev_ends_ws_or_op: &mut u64,
    out: &mut Vec<u32>,
) {
    for (index, chunk) in chunks.iter().enumerate() {
        // SAFETY: the caller guarantees SSE2 is available and each chunk is
        // exactly 64 bytes.
        let masks = unsafe { json_classify_block64_sse2(chunk) };
        emit_json_structurals(
            masks,
            index * 64,
            64,
            prev_escaped,
            prev_in_string,
            prev_ends_ws_or_op,
            out,
        );
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn json_index_chunks_neon(
    chunks: &[[u8; 64]],
    prev_escaped: &mut u64,
    prev_in_string: &mut u64,
    prev_ends_ws_or_op: &mut u64,
    out: &mut Vec<u32>,
) {
    for (index, chunk) in chunks.iter().enumerate() {
        // SAFETY: NEON is guaranteed on aarch64 and each chunk is exactly 64
        // bytes.
        let masks = unsafe { json_classify_block64_neon(chunk) };
        emit_json_structurals(
            masks,
            index * 64,
            64,
            prev_escaped,
            prev_in_string,
            prev_ends_ws_or_op,
            out,
        );
    }
}

/// RVV JSON structural chunk indexing entry point for `riscv64` builds
/// compiled with `target_feature = "v"`. Currently delegates to SWAR.
///
/// # Safety
/// Callers must ensure the RISC-V `V` extension is available at runtime.
#[cfg(all(target_arch = "riscv64", target_feature = "v"))]
unsafe fn json_index_chunks_rvv(
    chunks: &[[u8; 64]],
    prev_escaped: &mut u64,
    prev_in_string: &mut u64,
    prev_ends_ws_or_op: &mut u64,
    out: &mut Vec<u32>,
) {
    for (index, chunk) in chunks.iter().enumerate() {
        // SAFETY: the caller guarantees RVV is available and each chunk is 64
        // bytes.
        let masks = unsafe { json_classify_block64_rvv(chunk) };
        emit_json_structurals(
            masks,
            index * 64,
            64,
            prev_escaped,
            prev_in_string,
            prev_ends_ws_or_op,
            out,
        );
    }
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

    pub(crate) fn json_classify_block64_swar(bytes: &[u8]) -> super::JsonStructuralMasks {
        super::json_classify_block64_swar(bytes)
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn json_classify_block64_sse2(block: &[u8; 64]) -> super::JsonStructuralMasks {
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe { super::json_classify_block64_sse2(block) }
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn json_classify_block64_avx2(
        block: &[u8; 64],
    ) -> Option<super::JsonStructuralMasks> {
        if std::is_x86_feature_detected!("avx2") {
            Some({
                // SAFETY: AVX2 was just detected at runtime.
                unsafe { super::json_classify_block64_avx2(block) }
            })
        } else {
            None
        }
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn json_classify_block64_neon(block: &[u8; 64]) -> super::JsonStructuralMasks {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe { super::json_classify_block64_neon(block) }
    }

    #[cfg(all(target_arch = "riscv64", target_feature = "v"))]
    pub(crate) fn json_classify_block64_rvv(block: &[u8; 64]) -> super::JsonStructuralMasks {
        // SAFETY: `target_feature = "v"` is enabled; callers under RVV tests
        // must only invoke this hook on V-capable CPUs or emulators.
        unsafe { super::json_classify_block64_rvv(block) }
    }

    pub(crate) fn json_build_structural_index_swar(bytes: &[u8], out: &mut Vec<u32>) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let (chunks, tail) = bytes.as_chunks::<64>();
        let mut prev_escaped = 0u64;
        let mut prev_in_string = 0u64;
        let mut prev_ends_ws_or_op = 1u64;
        for (index, chunk) in chunks.iter().enumerate() {
            let masks = super::json_classify_block64_swar(chunk);
            super::emit_json_structurals(
                masks,
                index * 64,
                64,
                &mut prev_escaped,
                &mut prev_in_string,
                &mut prev_ends_ws_or_op,
                out,
            );
        }
        if !tail.is_empty() {
            let masks = super::json_classify_block64_swar(tail);
            super::emit_json_structurals(
                masks,
                chunks.len() * 64,
                tail.len(),
                &mut prev_escaped,
                &mut prev_in_string,
                &mut prev_ends_ws_or_op,
                out,
            );
        }
        prev_in_string != 0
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
