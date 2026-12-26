//! End-to-end tests for issue #567: streaming unbound `in_process` text applets
//! (`text.upper`, `text.lower`, `text.replace`, `text.trim_final_lf`) directly from
//! files and stdin to stdout in fixed 64 KiB chunks without hitting `--max-output-bytes`.
//!
//! Direct unit parity tests for `upper_stream`, `lower_stream`, `replace_stream`,
//! `trim_final_lf_stream`, and `lines_stream` across chunk sizes 1, 2, 3, 7, and 64
//! live in `src/applets/text.rs::tests` because `mod text` is private in
//! `src/applets/mod.rs`.

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

const CHUNK_SIZE: usize = 64 * 1024;
const ONE_MIB: &str = "1048576";

fn fixture() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let manifests = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    (dir, manifests)
}

fn write_script(dir: &Path, name: &str, script: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, script).unwrap();
    path
}

fn run_capture(
    dir: &Path,
    manifests: &Path,
    script_name: &str,
    script: &str,
    stdin_file: Option<&Path>,
    extra: &[&str],
) -> Output {
    let script_path = write_script(dir, script_name, script);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_execute"));
    cmd.current_dir(dir)
        .arg(&script_path)
        .arg("--manifest-dir")
        .arg(manifests)
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match stdin_file {
        Some(path) => {
            cmd.stdin(Stdio::from(File::open(path).unwrap()));
        }
        None => {
            cmd.stdin(Stdio::null());
        }
    }
    cmd.output().unwrap()
}

fn run_sha256(
    dir: &Path,
    manifests: &Path,
    script_name: &str,
    script: &str,
    stdin_file: Option<&Path>,
    extra: &[&str],
) -> (std::process::ExitStatus, [u8; 32], u64, String) {
    let script_path = write_script(dir, script_name, script);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_execute"));
    cmd.current_dir(dir)
        .arg(&script_path)
        .arg("--manifest-dir")
        .arg(manifests)
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match stdin_file {
        Some(path) => {
            cmd.stdin(Stdio::from(File::open(path).unwrap()));
        }
        None => {
            cmd.stdin(Stdio::null());
        }
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        let read = stdout.read(&mut buf).unwrap();
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total += read as u64;
    }
    let status = child.wait().unwrap();
    let stderr_text = stderr_thread.join().unwrap();
    (status, hasher.finalize().into(), total, stderr_text)
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// Build a single 64 KiB block containing ASCII, multi-byte UTF-8, Greek sigma,
/// and a literal `__SPLIT__` token positioned at the very end so concatenating
/// blocks puts occurrences both inside chunks and straddling 64 KiB boundaries.
fn build_64k_block() -> String {
    let pattern = "alpha-é-Straße-AΣ-AΣB-AΣ'B-__SPLIT__-ω!\n";
    let mut block = String::with_capacity(CHUNK_SIZE);
    while block.len() + pattern.len() <= CHUNK_SIZE - 9 {
        block.push_str(pattern);
    }
    // Pad with ASCII spaces so the trailing `__SPLIT__` straddles the 64 KiB boundary.
    let target = CHUNK_SIZE - 4;
    while block.len() < target {
        block.push(' ');
    }
    block.push_str("__SPLIT__");
    block
}

#[cfg(unix)]
#[test]
fn streaming_text_over_20_mib_succeeds_with_1_mib_limit_and_exact_sha256() {
    let (dir, manifests) = fixture();
    let big_path = dir.path().join("big.txt");
    let block = build_64k_block();
    let blocks = 340usize; // ~21.25 MiB (well over both 1 MiB and 16 MiB)
    {
        let mut writer = BufWriter::new(File::create(&big_path).unwrap());
        for _ in 0..blocks {
            writer.write_all(block.as_bytes()).unwrap();
        }
        writer.write_all(b"tail\n").unwrap();
        writer.flush().unwrap();
    }
    let file_len = fs::metadata(&big_path).unwrap().len();
    assert!(
        file_len > 20 * 1024 * 1024,
        "fixture must exceed 20 MiB, got {file_len} bytes"
    );

    // Precompute exact expected SHA-256 digests incrementally from the exact same block stream.
    let mut expected_upper = Sha256::new();
    let mut expected_lower = Sha256::new();
    let mut expected_trim = Sha256::new();
    let mut expected_replace = Sha256::new();
    let block_upper = block.to_uppercase();
    // Every block ends with `__SPLIT__` (`T` -> ASCII, no final sigma crosses block boundaries).
    let block_lower = block.to_lowercase();
    let block_replaced = block.replace("__SPLIT__", "__REPLACED__");
    assert!(
        !block.contains("__SPLIT____SPLIT__"),
        "block pattern must not introduce cross-block overlaps"
    );
    assert!(
        block.starts_with("alpha"),
        "block start must not continue __SPLIT__"
    );
    let tail = "tail\n";
    for _ in 0..blocks {
        expected_upper.update(block_upper.as_bytes());
        expected_lower.update(block_lower.as_bytes());
        expected_trim.update(block.as_bytes());
        expected_replace.update(block_replaced.as_bytes());
    }
    expected_upper.update(tail.to_uppercase().as_bytes());
    expected_lower.update(tail.to_lowercase().as_bytes());
    expected_trim.update(b"tail");
    expected_replace.update(tail.as_bytes());

    let expected_upper: [u8; 32] = expected_upper.finalize().into();
    let expected_lower: [u8; 32] = expected_lower.finalize().into();
    let expected_trim: [u8; 32] = expected_trim.finalize().into();
    let expected_replace: [u8; 32] = expected_replace.finalize().into();

    let extra = ["--max-output-bytes", ONE_MIB];

    // 1. text.upper from file
    let (status, digest, len, stderr) = run_sha256(
        dir.path(),
        &manifests,
        "upper_file.program",
        "read file \"big.txt\"\nthen text.upper\n",
        None,
        &extra,
    );
    assert!(status.success(), "text.upper (file) failed: {stderr}");
    assert_eq!(
        digest, expected_upper,
        "text.upper (file) SHA-256 mismatch (len={len})"
    );

    // 2. text.upper from stdin
    let (status, digest, len, stderr) = run_sha256(
        dir.path(),
        &manifests,
        "upper_stdin.program",
        "read from stdin\nthen text.upper\n",
        Some(&big_path),
        &extra,
    );
    assert!(status.success(), "text.upper (stdin) failed: {stderr}");
    assert_eq!(
        digest, expected_upper,
        "text.upper (stdin) SHA-256 mismatch (len={len})"
    );

    // 3. text.lower from file
    let (status, digest, len, stderr) = run_sha256(
        dir.path(),
        &manifests,
        "lower_file.program",
        "read file \"big.txt\"\nthen text.lower\n",
        None,
        &extra,
    );
    assert!(status.success(), "text.lower (file) failed: {stderr}");
    assert_eq!(
        digest, expected_lower,
        "text.lower (file) SHA-256 mismatch (len={len})"
    );

    // 4. text.replace from file (needles straddle every 64 KiB boundary)
    let (status, digest, len, stderr) = run_sha256(
        dir.path(),
        &manifests,
        "replace_file.program",
        "read file \"big.txt\"\nthen text.replace with old \"__SPLIT__\" and new \"__REPLACED__\"\n",
        None,
        &extra,
    );
    assert!(status.success(), "text.replace (file) failed: {stderr}");
    assert_eq!(
        digest, expected_replace,
        "text.replace (file) SHA-256 mismatch (len={len})"
    );

    // 5. text.trim_final_lf from file
    let (status, digest, len, stderr) = run_sha256(
        dir.path(),
        &manifests,
        "trim_file.program",
        "read file \"big.txt\"\nthen text.trim_final_lf\n",
        None,
        &extra,
    );
    assert!(
        status.success(),
        "text.trim_final_lf (file) failed: {stderr}"
    );
    assert_eq!(
        digest, expected_trim,
        "text.trim_final_lf (file) SHA-256 mismatch (len={len})"
    );
    assert_eq!(len, file_len - 1);
}

#[cfg(unix)]
#[test]
fn streaming_replace_across_64kib_boundaries_with_overlapping_and_utf8_needles() {
    let (dir, manifests) = fixture();
    let mut content = String::new();
    content.push_str(&"x".repeat(CHUNK_SIZE - 3));
    content.push_str("ababac");
    content.push_str(&"y".repeat(CHUNK_SIZE - 4));
    content.push_str("é😊é");
    content.push_str("ababac-end\n");
    let path = dir.path().join("boundary.txt");
    fs::write(&path, &content).unwrap();

    let out = run_capture(
        dir.path(),
        &manifests,
        "replace_overlap.program",
        "read file \"boundary.txt\"\nthen text.replace with old \"ababac\" and new \"Z\"\n",
        None,
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        sha256_bytes(&out.stdout),
        sha256_bytes(content.replace("ababac", "Z").as_bytes())
    );

    let out_utf8 = run_capture(
        dir.path(),
        &manifests,
        "replace_utf8.program",
        "read file \"boundary.txt\"\nthen text.replace with old \"é😊é\" and new \"Ω!\"\n",
        None,
        &[],
    );
    assert!(
        out_utf8.status.success(),
        "{}",
        String::from_utf8_lossy(&out_utf8.stderr)
    );
    assert_eq!(
        sha256_bytes(&out_utf8.stdout),
        sha256_bytes(content.replace("é😊é", "Ω!").as_bytes())
    );
}

#[cfg(unix)]
#[test]
fn streaming_text_applets_match_exact_unicode_and_sigma_semantics() {
    let (dir, manifests) = fixture();
    let input = "AΣ AΣB AΣ'B AΣ' A'Σ Σ ΣΣ AΣΣ Σ'a Σ'\u{0301}a Straße é😊\r\n";
    let path = dir.path().join("sigma.txt");
    fs::write(&path, input).unwrap();

    for (name, script, expected) in [
        (
            "upper",
            "read file \"sigma.txt\"\nthen text.upper\n",
            input.to_uppercase(),
        ),
        (
            "lower",
            "read file \"sigma.txt\"\nthen text.lower\n",
            input.to_lowercase(),
        ),
        (
            "trim",
            "read file \"sigma.txt\"\nthen text.trim_final_lf\n",
            input.strip_suffix('\n').unwrap().to_owned(),
        ),
    ] {
        let out = run_capture(
            dir.path(),
            &manifests,
            &format!("{name}.program"),
            script,
            None,
            &[],
        );
        assert!(
            out.status.success(),
            "{name} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, expected.as_bytes(), "{name} output mismatch");
    }
}

#[cfg(unix)]
#[test]
fn streaming_text_rejects_invalid_utf8() {
    let (dir, manifests) = fixture();
    let bad_path = dir.path().join("bad.bin");
    fs::write(&bad_path, b"valid\xFFtail").unwrap();

    for (name, script) in [
        ("upper", "read file \"bad.bin\"\nthen text.upper\n"),
        ("lower", "read file \"bad.bin\"\nthen text.lower\n"),
        (
            "replace",
            "read file \"bad.bin\"\nthen text.replace with old \"a\" and new \"b\"\n",
        ),
        ("trim", "read file \"bad.bin\"\nthen text.trim_final_lf\n"),
    ] {
        let out = run_capture(
            dir.path(),
            &manifests,
            &format!("bad_{name}.program"),
            script,
            None,
            &[],
        );
        assert!(!out.status.success(), "{name} must reject invalid UTF-8");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("UTF-8") || stderr.contains("utf-8"),
            "{name} stderr should mention UTF-8: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn bound_read_still_enforces_max_output_bytes() {
    let (dir, manifests) = fixture();
    let over_path = dir.path().join("over.txt");
    fs::write(&over_path, vec![b'a'; 1_500_000]).unwrap();

    let out = run_capture(
        dir.path(),
        &manifests,
        "bound.program",
        "read file \"over.txt\" as text\nrun text.upper with text text\n",
        None,
        &["--max-output-bytes", ONE_MIB],
    );
    assert!(
        !out.status.success(),
        "bound read exceeding --max-output-bytes must fail"
    );
}
