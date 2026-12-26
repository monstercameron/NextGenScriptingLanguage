//! Issue #89: a final diagnostic must reach a stderr reader that drains the pipe slowly. The whole
//! message takes longer than the old single write bound to deliver, but every chunk is accepted
//! within its own bound, so nothing is cut off.
//!
//! Uses only safe Rust (no `unsafe` blocks) and byte-rate `Condvar` + `Instant` pacing rather than
//! blind per-read sleeps, so short reads never blow up total runtime and scheduler stalls catch up
//! immediately without stacking extra delay.
#![cfg(unix)]
use std::{
    fs,
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

const MESSAGE_PAD_BYTES: usize = 200_000;
const CHUNK_BYTES: usize = 4096;
/// Pace draining at ~50 KiB/s (20 us/byte, ~82 ms per 4 KiB read).
/// A 64 KiB pipe buffers the start of the 200 KiB diagnostic; draining the remaining ~136 KiB
/// takes ~2.7 s — past the old 2 s whole-message bound — while each 4 KiB chunk completes well
/// within the 2 s per-chunk bound (`DIAGNOSTIC_MAX_WAIT`).
const MICROS_PER_BYTE: u64 = 20;
const MAX_PACE_STEP: Duration = Duration::from_millis(200);

#[test]
fn a_slowly_draining_stderr_reader_receives_the_whole_final_diagnostic() {
    let directory = tempfile::tempdir().unwrap();
    let message = format!("{}END-OF-DIAGNOSTIC", "x".repeat(MESSAGE_PAD_BYTES));
    let program = directory.path().join("fail.program");
    fs::write(&program, format!("fail with message \"{message}\"\n")).unwrap();
    let manifests = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory.path())
        .arg("run")
        .arg(&program)
        .arg("--manifest-dir")
        .arg(&manifests)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut received = Vec::new();
    let mut buffer = [0u8; CHUNK_BYTES];
    let mut started: Option<Instant> = None;
    let pace_lock = Mutex::new(());
    let pace_cond = Condvar::new();
    let mut guard = pace_lock.lock().unwrap();
    loop {
        let read = match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => panic!("failed reading child stderr: {err}"),
        };
        received.extend_from_slice(&buffer[..read]);
        let start = *started.get_or_insert_with(Instant::now);
        let target = Duration::from_micros((received.len() as u64).saturating_mul(MICROS_PER_BYTE));
        let mut remaining = target.saturating_sub(start.elapsed()).min(MAX_PACE_STEP);
        let deadline = Instant::now() + remaining;
        while !remaining.is_zero() {
            let (next_guard, result) = pace_cond.wait_timeout(guard, remaining).unwrap();
            guard = next_guard;
            if result.timed_out() {
                break;
            }
            remaining = deadline.saturating_duration_since(Instant::now());
        }
    }
    drop(guard);
    let elapsed = started.map_or(Duration::ZERO, |start| start.elapsed());
    let status = child.wait().unwrap();
    let received = String::from_utf8_lossy(&received);
    assert_eq!(status.code(), Some(1), "unexpected exit status: {status}");
    assert!(
        received.contains(&message),
        "diagnostic was truncated after {elapsed:?}: {} of {} bytes",
        received.len(),
        message.len()
    );
}
