//! Portable regression tests for issue #531: Windows supervision polling,
//! adaptive wait/backoff scheduling, bounded buffer reuse, and source invariants.
//!
//! Runs on both Linux and Windows (no file-level `#[cfg(unix)]` or
//! `#[cfg(windows)]`). Because `src/runtime/windows_{process,stdio,listener}.rs`
//! are gated behind `#[cfg(windows)]` in `src/runtime.rs` and
//! `src/runtime/service.rs`, these tests verify both:
//! 1. The exact adaptive backoff, 64-handle window rotation, timeout clamping,
//!    and bounded buffer pool algorithms with source-constant parity checks.
//! 2. Source invariants across all three Windows runtime files (documented
//!    `unsafe` blocks, absence of fixed 1 ms / 2 ms / 5 ms spin sleeps, presence
//!    of `WaitForMultipleObjects` / `WaitForSingleObject` / `Pump::wait_readable`,
//!    and zero-copy owned writes in `windows_stdio.rs`).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

const SUPERVISION_SLICE: Duration = Duration::from_millis(10);
const SUPERVISION_MAX_SLICE: Duration = Duration::from_millis(50);
const MAX_SUPERVISION_WAIT_HANDLES: usize = 64;

const CONTENTION_WAIT_INITIAL: Duration = Duration::from_millis(1);
const CONTENTION_WAIT_MAX: Duration = Duration::from_millis(25);
const COOPERATIVE_WAIT_INITIAL: Duration = Duration::from_millis(5);
const COOPERATIVE_WAIT_MAX: Duration = Duration::from_millis(50);

const MAX_REUSABLE_IO_BUFFERS: usize = 16;
const MAX_REUSABLE_IO_BUFFER_CAP: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PortableWaitSchedule {
    initial: Duration,
    max: Duration,
    current: Duration,
}

impl PortableWaitSchedule {
    const fn new(initial: Duration, max: Duration) -> Self {
        let bounded_max = if max.as_nanos() < initial.as_nanos() {
            initial
        } else {
            max
        };
        Self {
            initial,
            max: bounded_max,
            current: initial,
        }
    }

    fn record_activity(&mut self) {
        self.current = self.initial;
    }

    fn next_wait_capped(&mut self, deadline: Option<Instant>) -> Duration {
        let slice = self.current;
        let next = self.current.saturating_mul(2);
        self.current = if next > self.max { self.max } else { next };
        match deadline {
            Some(end) => end.saturating_duration_since(Instant::now()).min(slice),
            None => slice,
        }
    }
}

fn duration_to_wait_ms(duration: Duration) -> u32 {
    duration.as_millis().min(u128::from(u32::MAX - 1)) as u32
}

fn next_wait_window<'a>(handles: &'a [usize], offset: &mut usize) -> &'a [usize] {
    let len = handles.len();
    if len <= MAX_SUPERVISION_WAIT_HANDLES {
        *offset = 0;
        return handles;
    }
    let start = (*offset % len).min(len - MAX_SUPERVISION_WAIT_HANDLES);
    *offset = (start + MAX_SUPERVISION_WAIT_HANDLES) % len;
    &handles[start..start + MAX_SUPERVISION_WAIT_HANDLES]
}

fn simulated_idle_wakeups(mut schedule: PortableWaitSchedule, horizon: Duration) -> usize {
    let mut elapsed = Duration::ZERO;
    let mut wakeups = 0usize;
    while elapsed < horizon {
        let step = schedule.next_wait_capped(None);
        assert!(!step.is_zero(), "wait step must make progress");
        elapsed = elapsed.saturating_add(step);
        wakeups += 1;
    }
    wakeups
}

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("reading {}: {err}", path.display()))
}

fn strip_strings_and_comments(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if ch == '\\' {
                out.push(' ');
                out.push(' ');
                i += 2;
                continue;
            }
            if ch == q {
                quote = None;
            }
            out.push(' ');
        } else if ch == '"' || ch == '\'' {
            if ch == '\''
                && i + 2 < chars.len()
                && chars[i + 2] != '\''
                && chars[i + 1].is_alphabetic()
            {
                out.push(ch);
            } else {
                quote = Some(ch);
                out.push(' ');
            }
        } else if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            break;
        } else {
            out.push(ch);
        }
        i += 1;
    }
    out
}

fn assert_every_unsafe_documented(relative: &str, source: &str) {
    let lines: Vec<&str> = source.lines().collect();
    let mut found = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let code = strip_strings_and_comments(line);
        let has_unsafe_block = code.contains("unsafe {") || code.contains("unsafe{");
        let has_unsafe_impl = code.contains("unsafe impl ");
        if !(has_unsafe_block || has_unsafe_impl) {
            continue;
        }
        found += 1;
        let mut ok = line.contains("SAFETY:");
        let mut back = idx;
        while !ok && back > 0 {
            back -= 1;
            let prev = lines[back].trim();
            if !prev.starts_with("//") {
                break;
            }
            if prev.contains("SAFETY:") {
                ok = true;
            }
        }
        assert!(
            ok,
            "{relative}:{} has an unsafe block/impl without a SAFETY: comment immediately above it",
            idx + 1
        );
    }
    assert!(
        found > 0,
        "{relative}: expected to inspect at least one unsafe block"
    );
}

#[test]
fn supervision_wait_schedule_backs_off_resets_and_clamps_deadline() {
    let mut schedule = PortableWaitSchedule::new(SUPERVISION_SLICE, SUPERVISION_MAX_SLICE);
    assert_eq!(schedule.next_wait_capped(None), Duration::from_millis(10));
    assert_eq!(schedule.next_wait_capped(None), Duration::from_millis(20));
    assert_eq!(schedule.next_wait_capped(None), Duration::from_millis(40));
    assert_eq!(schedule.next_wait_capped(None), Duration::from_millis(50));
    assert_eq!(schedule.next_wait_capped(None), Duration::from_millis(50));

    // Activity resets immediately back to the active slice.
    schedule.record_activity();
    assert_eq!(schedule.next_wait_capped(None), Duration::from_millis(10));

    // Past deadline returns zero without sleeping.
    let expired = Instant::now().checked_sub(Duration::from_millis(5));
    if let Some(expired) = expired {
        assert_eq!(schedule.next_wait_capped(Some(expired)), Duration::ZERO);
    }

    // Imminent deadline caps the returned slice.
    let short_deadline = Instant::now() + Duration::from_millis(3);
    assert!(schedule.next_wait_capped(Some(short_deadline)) <= Duration::from_millis(3));
}

#[test]
fn adaptive_wait_policy_contention_and_cooperative_bounds() {
    let mut contention = PortableWaitSchedule::new(CONTENTION_WAIT_INITIAL, CONTENTION_WAIT_MAX);
    assert_eq!(contention.next_wait_capped(None), Duration::from_millis(1));
    assert_eq!(contention.next_wait_capped(None), Duration::from_millis(2));
    assert_eq!(contention.next_wait_capped(None), Duration::from_millis(4));
    assert_eq!(contention.next_wait_capped(None), Duration::from_millis(8));
    assert_eq!(contention.next_wait_capped(None), Duration::from_millis(16));
    assert_eq!(contention.next_wait_capped(None), Duration::from_millis(25));
    assert_eq!(contention.next_wait_capped(None), Duration::from_millis(25));

    let mut coop = PortableWaitSchedule::new(COOPERATIVE_WAIT_INITIAL, COOPERATIVE_WAIT_MAX);
    assert_eq!(coop.next_wait_capped(None), Duration::from_millis(5));
    assert_eq!(coop.next_wait_capped(None), Duration::from_millis(10));
    assert_eq!(coop.next_wait_capped(None), Duration::from_millis(20));
    assert_eq!(coop.next_wait_capped(None), Duration::from_millis(40));
    assert_eq!(coop.next_wait_capped(None), Duration::from_millis(50));
    assert_eq!(coop.next_wait_capped(None), Duration::from_millis(50));
}

#[test]
fn idle_wakeup_budget_for_one_second_proves_zero_1ms_spin() {
    let one_sec = Duration::from_secs(1);

    let supervision_wakeups = simulated_idle_wakeups(
        PortableWaitSchedule::new(SUPERVISION_SLICE, SUPERVISION_MAX_SLICE),
        one_sec,
    );
    assert!(
        supervision_wakeups <= 25,
        "supervision woke {supervision_wakeups} times in 1s (expected <= 25, old 1ms loop was ~1000)"
    );

    let contention_wakeups = simulated_idle_wakeups(
        PortableWaitSchedule::new(CONTENTION_WAIT_INITIAL, CONTENTION_WAIT_MAX),
        one_sec,
    );
    assert!(
        contention_wakeups <= 45,
        "contention backoff woke {contention_wakeups} times in 1s (expected <= 45, old 1ms loop was ~1000)"
    );

    let cooperative_wakeups = simulated_idle_wakeups(
        PortableWaitSchedule::new(COOPERATIVE_WAIT_INITIAL, COOPERATIVE_WAIT_MAX),
        one_sec,
    );
    assert!(
        cooperative_wakeups <= 25,
        "cooperative wait woke {cooperative_wakeups} times in 1s (expected <= 25, old 5ms loop was ~200)"
    );
}

#[test]
fn wait_window_rotation_covers_all_handles_over_64_limit() {
    for total in [1usize, 64, 80, 130] {
        let handles: Vec<usize> = (0..total).collect();
        let mut offset = 0usize;
        let mut seen = BTreeSet::new();
        for _ in 0..4 {
            let window = next_wait_window(&handles, &mut offset);
            assert!(window.len() <= MAX_SUPERVISION_WAIT_HANDLES);
            if total <= MAX_SUPERVISION_WAIT_HANDLES {
                assert_eq!(window.len(), total);
            } else {
                assert_eq!(window.len(), MAX_SUPERVISION_WAIT_HANDLES);
            }
            for &h in window {
                seen.insert(h);
            }
        }
        assert_eq!(
            seen.len(),
            total,
            "rotating wait window missed handles for total={total}"
        );
    }
}

#[test]
fn duration_to_wait_ms_never_returns_infinite() {
    assert_eq!(duration_to_wait_ms(Duration::ZERO), 0);
    assert_eq!(duration_to_wait_ms(Duration::from_millis(50)), 50);
    assert_eq!(
        duration_to_wait_ms(Duration::from_millis(u64::from(u32::MAX))),
        u32::MAX - 1
    );
    assert_eq!(duration_to_wait_ms(Duration::MAX), u32::MAX - 1);
    assert_ne!(duration_to_wait_ms(Duration::MAX), u32::MAX);
}

#[test]
fn reusable_buffer_pool_enforces_count_and_capacity_bounds() {
    let mut pool: Vec<Vec<u8>> = Vec::new();
    let return_buf = |pool: &mut Vec<Vec<u8>>, mut buf: Vec<u8>| {
        if buf.capacity() == 0 || buf.capacity() > MAX_REUSABLE_IO_BUFFER_CAP {
            return;
        }
        buf.clear();
        if pool.len() < MAX_REUSABLE_IO_BUFFERS {
            pool.push(buf);
        }
    };

    // Oversized buffers are dropped instead of pinned in memory.
    return_buf(
        &mut pool,
        Vec::with_capacity(MAX_REUSABLE_IO_BUFFER_CAP + 1),
    );
    assert!(pool.is_empty());

    // Zero-capacity buffers are ignored.
    return_buf(&mut pool, Vec::new());
    assert!(pool.is_empty());

    // Pool count is strictly capped at MAX_REUSABLE_IO_BUFFERS.
    for _ in 0..(MAX_REUSABLE_IO_BUFFERS + 10) {
        return_buf(&mut pool, Vec::with_capacity(1024));
    }
    assert_eq!(pool.len(), MAX_REUSABLE_IO_BUFFERS);
}

#[test]
fn constant_parity_with_windows_source_files() {
    let process = repo_file("src/runtime/windows_process.rs");
    let stdio = repo_file("src/runtime/windows_stdio.rs");

    assert!(process.contains("const SUPERVISION_SLICE: Duration = Duration::from_millis(10);"));
    assert!(process.contains("const SUPERVISION_MAX_SLICE: Duration = Duration::from_millis(50);"));
    assert!(process.contains("const MAX_SUPERVISION_WAIT_HANDLES: usize = 64;"));

    assert!(stdio.contains("const CONTENTION_WAIT_INITIAL: Duration = Duration::from_millis(1);"));
    assert!(stdio.contains("const CONTENTION_WAIT_MAX: Duration = Duration::from_millis(25);"));
    assert!(stdio.contains("const COOPERATIVE_WAIT_INITIAL: Duration = Duration::from_millis(5);"));
    assert!(stdio.contains("const COOPERATIVE_WAIT_MAX: Duration = Duration::from_millis(50);"));
    assert!(stdio.contains("const MAX_REUSABLE_IO_BUFFERS: usize = 16;"));
    assert!(stdio.contains("const MAX_REUSABLE_IO_BUFFER_CAP: usize = 64 * 1024;"));
}

#[test]
fn source_invariants_no_undocumented_unsafe_or_1ms_spin_loops() {
    let files = [
        (
            "src/runtime/windows_process.rs",
            repo_file("src/runtime/windows_process.rs"),
        ),
        (
            "src/runtime/windows_stdio.rs",
            repo_file("src/runtime/windows_stdio.rs"),
        ),
        (
            "src/runtime/windows_listener.rs",
            repo_file("src/runtime/windows_listener.rs"),
        ),
    ];

    let forbidden_polls = [
        "std::thread::sleep(Duration::from_millis(1))",
        "std::thread::sleep(std::time::Duration::from_millis(1))",
        "std::thread::sleep(Duration::from_millis(2))",
        "std::thread::sleep(std::time::Duration::from_millis(2))",
        "std::thread::sleep(Duration::from_millis(5))",
        "std::thread::sleep(std::time::Duration::from_millis(5))",
        "recv_timeout(Duration::from_millis(5))",
    ];

    for (relative, source) in &files {
        assert_every_unsafe_documented(relative, source);
        for (idx, line) in source.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            for pattern in forbidden_polls {
                assert!(
                    !line.contains(pattern),
                    "{relative}:{} contains forbidden fixed-poll pattern `{pattern}`",
                    idx + 1
                );
            }
        }
    }

    let process = &files[0].1;
    assert!(process.contains("WaitForMultipleObjects"));
    assert!(process.contains("WaitForSingleObject"));
    assert!(process.contains("struct SupervisionWaitSchedule"));
    assert!(process.contains("fn next_wait_window"));
    assert!(process.contains("fn duration_to_wait_ms"));

    let stdio = &files[1].1;
    assert!(stdio.contains("struct AdaptiveWaitPolicy"));
    assert!(stdio.contains("fn take_io_buffer"));
    assert!(stdio.contains("fn return_io_buffer"));
    assert!(
        !stdio.contains("write_with_deadline(fd, &bytes, cancelled, deadline)"),
        "write_with_deadline_owned_reusing must not unconditionally copy owned Vec<u8> buffers"
    );

    let listener = &files[2].1;
    assert!(listener.contains("fn wait_for_listener_event"));
    assert!(listener.contains("pump.wait_readable(timeout)"));
    assert!(listener.contains("WaitForMultipleObjects"));
    assert!(listener.contains("SupervisionWaitSchedule::supervision()"));
    assert!(listener.contains("next_wait_window"));
}
