# Unsafe Code and Memory-Safety Audit

This document records the live inventory of `unsafe` code across `src/`, `tests/`, and `browser/`, the automated invariants that keep those boundaries documented and checked, and concrete candidates for consolidating repeated FFI patterns into small audited wrappers. It supports ongoing tracking for issue #88.

## Live Inventory

Generated from (baseline snapshot; concurrent edits to `src/` and `tests/` may shift counts, so re-run `--summary` for live totals):

```sh
python3 tools/check_unsafe.py --summary
python3 tools/check_unsafe.py --audit-json
```

### Totals by tree

| Tree | Files | `unsafe` blocks | `unsafe impl` | `unsafe fn` | Total |
|---|---:|---:|---:|---:|---:|
| `src/` | 49 | 588 | 2 | 6 | 596 |
| `tests/` | 58 | 261 | 2 | 7 | 270 |
| `browser/` | 1 | 2 | 0 | 0 | 2 |
| **Total** | **108** | **851** | **4** | **13** | **868** |

All **855** `unsafe` blocks and `unsafe impl` declarations carry a `// SAFETY:` comment (**0 missing**).

### Totals by category

| Category | Total | Blocks | Impls | Fns | Undocumented (blocks/impls gated; fns advisory) |
|---|---:|---:|---:|---:|---:|
| `POSIX FFI` | 215 | 213 | 0 | 2 | 2 (`unsafe fn` SIMD helpers) |
| `Win32 FFI` | 148 | 147 | 1 | 0 | 0 |
| `macOS FFI` | 24 | 24 | 0 | 0 | 0 |
| `test-only` | 481 | 467 | 3 | 11 | 10 (`GlobalAlloc` method overrides) |
| **Total** | **868** | **851** | **4** | **13** | **12 (`unsafe fn` only; 0 blocks/impls)** |

> **Classification note:** `tools/check_unsafe.py` groups every site into the four categories above using path, enclosing `#[cfg(...)]`/`#[test]` scopes, and statement-local Win32/macOS symbols. A small subset of the `POSIX FFI` bucket consists of non-FFI/Wasm/SIMD low-level operations rather than libc calls:
> - `src/applets/shared.rs` (6 blocks, 2 `unsafe fn`): AVX2/NEON JSON escape length counting.
> - `src/program_files.rs` (2 blocks): `OsStr::from_encoded_bytes_unchecked`.
> - `src/runtime/invocation_io.rs` (1 `unsafe fn` + 1 block): `capture_read_into` (`Vec::set_len`).
> - `src/remote.rs` (2 blocks): `SecretToken`/`SecretHeader` volatile zeroing on drop.
> - `src/security.rs` (2 blocks): panic-hook function pointer `transmute` and volatile secret zeroing.
> - `browser/src/lib.rs` (2 blocks): WebAssembly `Box::from_raw` buffer handoff.

### Highest-concentration production files

| File | Total | Breakdown | Categories |
|---|---:|---|---|
| `src/runtime/stdio.rs` | 106 | 106 blocks | POSIX FFI: 20, test-only: 86 |
| `src/security.rs` | 69 | 69 blocks | POSIX FFI: 7, Win32 FFI: 42, macOS FFI: 2, test-only: 18 |
| `src/platform/windows.rs` | 63 | 63 blocks | Win32 FFI: 51, test-only: 12 |
| `src/agent/daemon.rs` | 61 | 61 blocks | POSIX FFI: 44, macOS FFI: 1, test-only: 16 |
| `src/runtime/unix_process.rs` | 56 | 56 blocks | POSIX FFI: 29, macOS FFI: 15, test-only: 12 |
| `src/platform/unix_ffi.rs` | 28 | 28 blocks | POSIX FFI: 10, macOS FFI: 3, test-only: 15 |
| `src/ipc/windows.rs` | 22 | 21 blocks, 1 impl | Win32 FFI: 22 |
| `src/runtime/checkpoint.rs` | 18 | 18 blocks | POSIX FFI: 14, test-only: 4 |
| `src/capabilities.rs` | 17 | 17 blocks | POSIX FFI: 11, test-only: 6 |
| `src/runtime/cache.rs` | 17 | 17 blocks | POSIX FFI: 16, test-only: 1 |
| `src/desktop.rs` | 9 | 9 blocks | POSIX FFI: 4, Win32 FFI: 5 |
| `src/ui/app.rs` | 9 | 9 blocks | POSIX FFI: 4, Win32 FFI: 5 |
| `src/applets/shared.rs` | 8 | 6 blocks, 2 fns | POSIX FFI: 6, test-only: 2 |
| `src/privilege.rs` | 8 | 8 blocks | POSIX FFI: 8 |
| `src/prompt.rs` | 7 | 7 blocks | POSIX FFI: 4, Win32 FFI: 3 |
| `src/runtime/invocation_io.rs` | 6 | 5 blocks, 1 fn | POSIX FFI: 1, test-only: 5 |
| `src/runtime/windows_stdio.rs` | 6 | 6 blocks | Win32 FFI: 6 |

The highest-concentration test files are `tests/fixtures/native_fixture.rs` (31), `tests/lane_o_double_interrupt_cleanup.rs` (18), `tests/windows_native.rs` (17), `src/runtime.rs` (15, `#[cfg(test)]`), `tests/kill_grace.rs` (15), `tests/applet_executable_pinning_windows.rs` (14), `tests/contract_cli.rs` (14), and `tests/issue_927_terminal_panic.rs` (12).

### All `unsafe impl` declarations (4)

| Location | Trait | Category | Documented |
|---|---|---|---|
| `src/ipc/windows.rs:295` | `Send for Pending` | Win32 FFI | Yes (`// SAFETY:`) |
| `src/runtime/checkpoint/lane_v3_tests.rs:19` | `GlobalAlloc for CountingAllocator` | test-only | Yes (`// SAFETY:`) |
| `tests/opt_allocations.rs:39` | `GlobalAlloc for CountingSystem` | test-only | Yes (`// SAFETY:`) |
| `tests/perf_inprocess.rs:31` | `GlobalAlloc for CountingAllocator` | test-only | Yes (`// SAFETY:`) |

### All `unsafe fn` declarations (13)

- `src/runtime/invocation_io.rs:140` (`capture_read_into`): has `# Safety` doc comment.
- `src/applets/shared.rs:405` (`escape_extra_avx2`) and `src/applets/shared.rs:455` (`escape_extra_neon`): private SIMD helpers; safety invariants are currently stated on the inner `unsafe` blocks rather than as `# Safety` doc sections.
- Test/benchmark `GlobalAlloc` method overrides (10): `src/runtime/checkpoint/lane_v3_tests.rs` (3), `tests/opt_allocations.rs` (4), `tests/perf_inprocess.rs` (3). Their safety contracts are inherited from `std::alloc::GlobalAlloc`.

## Enforced Invariants

1. **Compiler and Clippy lints (`Cargo.toml`):**
   - `[lints.rust] unsafe_op_in_unsafe_fn = "deny"` — every unsafe operation inside an `unsafe fn` must sit in its own explicit `unsafe { ... }` block with its own rationale.
   - `[lints.clippy] undocumented_unsafe_blocks = "deny"` — Clippy rejects undocumented `unsafe` blocks on every compiled target.
2. **Cross-platform static gate (`tools/check_unsafe.py`):**
   - Scans every Rust file under `src/`, `tests/`, `browser/`, `fuzz/`, `examples/`, and `benches/` regardless of host OS `cfg` flags.
   - Exits `1` if any `unsafe` block or `unsafe impl` lacks a `// SAFETY:` comment in the immediately preceding comment block or on the same line.
   - Provides `--list`, `--summary`, and `--audit-json` modes for inventory and auditing.
   - Covered by unit tests in `tools/test_check_unsafe.py` (including wrapped multiline `// SAFETY:` comments, `unsafe impl` enforcement, `#[cfg(not(windows))]` handling, and JSON/summary reporting).
3. **Nightly dynamic checks (`.github/workflows/sanitizers.yml`):**
   - **Miri (`-Zmiri-strict-provenance`):** Runs pure library modules under strict isolation: `parser::`, `contracts::`, `applets::env_file::`, `ast::`, `structured::`, `redact::`, `inputs::`, `compare::`, `merge3::`, `gsettings_value::`, `desktop_entry::`, and `ssrf::`.
   - **Miri (cwd allowed, `-Zmiri-strict-provenance -Zmiri-disable-isolation`):** Runs `diagnostics::` separately because it calls `std::env::current_dir()`.
   - **AddressSanitizer (`-Zsanitizer=address`):** Runs `cargo +nightly test -Zbuild-std --locked --target x86_64-unknown-linux-gnu --lib` with `ASAN_OPTIONS=detect_leaks=0:abort_on_error=1`.
   - **ThreadSanitizer (`-Zsanitizer=thread`):** Runs the same library unit-test suite with `TSAN_OPTIONS=halt_on_error=1`.
   - **Failure reporting:** The `report-failure` job opens or comments on the `"Nightly sanitizer failure tracking"` issue when a scheduled run fails.

## Existing Audited Wrapper Layer

`src/platform/unix_ffi.rs` already centralizes core descriptor and identity wrappers:
- `mark_inherited_descriptors_close_on_exec` (Linux `SYS_close_range` + `/proc/self/fd` fallback; macOS `/dev/fd` + `libproc::proc_pidinfo` fallback)
- `status_flags` / `set_status_flags` / `set_nonblocking` / `set_close_on_exec` / `duplicate_cloexec`
- `poll_one`
- `effective_uid`

Each wrapper converts `-1` returns into `io::Error` and documents the kernel contract once at the wrapper boundary.

## Candidates for Safe FFI Wrapper Consolidation

Based on call-site repetition across `src/`:

1. **Terminal raw-mode save / write / restore (`src/desktop.rs:1816-1885`, `src/ui/app.rs:1652-1695`):**
   - Both modules duplicate nearly identical POSIX (`tcgetattr` / `write` / `tcsetattr`) and Win32 (`GetStdHandle` / `GetConsoleMode` / `WriteFile` / `SetConsoleMode`) panic-safe terminal restoration blocks.
   - Moving these into a single lock-free helper module (e.g., `src/runtime/terminal.rs` or a dedicated platform helper) removes duplicated `unsafe` code and keeps panic-safe invariants in one place.
2. **POSIX `fcntl` descriptor operations (`src/runtime/stdio.rs` — 30 calls, plus remaining call sites for 52 total across `src/`):**
   - Audit remaining direct `libc::fcntl` call sites outside `src/platform/unix_ffi.rs` and route descriptor-flag queries/mutations and `F_DUPFD_CLOEXEC` through `unix_ffi`.
3. **Win32 security descriptor & `LocalFree` RAII guard (`src/security.rs` — 7 `LocalFree` calls, `src/platform/windows.rs` — 3 `LocalFree` calls):**
   - Wrap allocations returned by `ConvertStringSecurityDescriptorToSecurityDescriptorW` / `GetNamedSecurityInfoW` in a small `OwnedLocalAlloc` (calling `LocalFree` on `Drop`), and encapsulate `GetAce` / `ACCESS_ALLOWED_ACE` bounds checking into safe iterator/view helpers.
4. **Signal handler registration and mask helpers (`src/runtime/stdio.rs`, `src/agent/daemon.rs`, `src/runtime/unix_process.rs`):**
   - `libc::sigaction` (13 calls), `libc::sigemptyset` (8 calls), `libc::signal` (7 calls), and `libc::pthread_sigmask` (4 calls) are scattered across process and stdio setup paths. Small helpers enforcing `SigSet` initialization and async-signal-safe disposition updates would shrink repeated boilerplate.
5. **Sensitive buffer zeroization (`src/remote.rs:70-115`, `src/security.rs:570`):**
   - `SecretToken`, `SecretHeader`, and `src/security.rs` each repeat `as_mut_vec` + `std::ptr::write_volatile(byte, 0)` + `compiler_fence(Ordering::SeqCst)`. A shared `zeroize_string(&mut String)` helper confines that invariant to one audited function.
6. **File-descriptor adoption and `dirent::d_name` reads (`src/agent/daemon.rs`, `src/privilege.rs`, `src/runtime/cache.rs`, `src/runtime/checkpoint.rs`):**
   - Repeated `OwnedFd::from_raw_fd` / `File::from_raw_fd` immediately after checking raw `>= 0` returns and `CStr::from_ptr((*entry).d_name.as_ptr())` can sit behind small narrow helpers where ownership and NUL-termination are verified once.
7. **SIMD helper `# Safety` headers (`src/applets/shared.rs:405,455`):**
   - Add explicit `# Safety` doc sections to `escape_extra_avx2` and `escape_extra_neon` matching `capture_read_into` in `src/runtime/invocation_io.rs:140` (noting AVX2 runtime detection requirement vs. aarch64 NEON baseline).

## Remaining Verification

- Confirm green nightly runs of the expanded `miri` matrix, `asan`, and `tsan` jobs in `.github/workflows/sanitizers.yml` on GitHub Actions Linux runners (in particular verifying that no new pure-module test touches an isolated OS interface under `-Zmiri-strict-provenance`).
- Execute the wrapper consolidations above in separate, focused PRs with platform CI coverage (Linux, macOS, Windows).
