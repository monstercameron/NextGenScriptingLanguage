//! Durability ordering, fault-injection, and recovery tests for `fs.transaction` (#819).
//!
//! Always-on tests exercise the normal journal ordering, checksummed state persistence,
//! removal/compensation, and conflict preservation paths. Failpoint-gated tests require
//! `--features failpoints` and spawn fresh subprocesses because `src/failpoint.rs` reads
//! `EXECUTE_FAILPOINT` once per process.
//!
//! Run always-on tests:
//!   `cargo test --test issue_819_transaction_durability`
//! Run with journal sync failpoints:
//!   `cargo test --features failpoints --test issue_819_transaction_durability`

use flow::applets::{execute, AppletError};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn apply_args(journal: &Path, files: &[(&Path, &str, &str)]) -> Map<String, Value> {
    json!({
        "journal": journal,
        "operations": files
            .iter()
            .map(|(path, before, after)| {
                json!({
                    "path": path,
                    "expected_content_hash": sha256_hex(before.as_bytes()),
                    "action": "write",
                    "content": after,
                })
            })
            .collect::<Vec<_>>(),
    })
    .as_object()
    .expect("object args")
    .clone()
}

fn recover_args(journal: &Path, decision: &str) -> Map<String, Value> {
    json!({
        "journal": journal,
        "decision": decision,
    })
    .as_object()
    .expect("object args")
    .clone()
}

fn run_applet(operation: &str, args: &Map<String, Value>) -> Result<Value, AppletError> {
    execute(operation, args, &[])
}

fn read_journal_envelope(journal: &Path) -> Value {
    let raw = fs::read(journal.join("journal.json")).expect("read journal.json");
    let envelope: Value = serde_json::from_slice(&raw).expect("valid journal JSON");
    let checksum = envelope["checksum"]
        .as_str()
        .expect("checksum string in journal envelope");
    assert_eq!(checksum.len(), 64, "checksum must be SHA-256 hex");
    assert!(
        checksum
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "checksum must be lowercase hex: {checksum}"
    );
    // Verify checksum over the exact raw JSON object stored at `"data"`.
    #[derive(serde::Deserialize)]
    struct RawEnvelope<'a> {
        checksum: &'a str,
        #[serde(borrow)]
        data: &'a serde_json::value::RawValue,
    }
    let raw_envelope: RawEnvelope<'_> =
        serde_json::from_slice(&raw).expect("parse raw journal envelope");
    assert_eq!(
        sha256_hex(raw_envelope.data.get().as_bytes()),
        raw_envelope.checksum,
        "journal checksum must match raw data payload"
    );
    envelope
}

fn staging_entries(parent: &Path) -> Vec<String> {
    fs::read_dir(parent)
        .expect("read parent directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".prepare.") || name.ends_with(".tmp"))
        .collect()
}

#[test]
fn commit_leaves_valid_checksummed_journal_and_no_staging_leftovers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let first = temp.path().join("first.conf");
    let second = temp.path().join("second.conf");
    let journal = temp.path().join("journal");
    fs::write(&first, "before-1").expect("write first");
    fs::write(&second, "before-2").expect("write second");

    let receipt = run_applet(
        "fs.transaction",
        &apply_args(
            &journal,
            &[
                (&first, "before-1", "after-1"),
                (&second, "before-2", "after-2"),
            ],
        ),
    )
    .expect("transaction apply succeeds");

    assert_eq!(receipt["status"], "committed");
    assert_eq!(fs::read_to_string(&first).expect("read first"), "after-1");
    assert_eq!(fs::read_to_string(&second).expect("read second"), "after-2");
    assert!(staging_entries(temp.path()).is_empty());
    assert!(staging_entries(&journal).is_empty());

    let envelope = read_journal_envelope(&journal);
    assert_eq!(envelope["data"]["state"], "committed");
    let entries = envelope["data"]["entries"]
        .as_array()
        .expect("entries array");
    assert_eq!(entries.len(), 2);
    for entry in entries {
        assert_eq!(entry["state"], "applied");
    }
}

#[test]
fn existing_journal_refuses_to_overwrite_or_mutate_targets() {
    let temp = tempfile::tempdir().expect("tempdir");
    let target = temp.path().join("config.toml");
    let journal = temp.path().join("journal");
    fs::write(&target, "v1").expect("write target");

    let first_receipt = run_applet(
        "fs.transaction",
        &apply_args(&journal, &[(&target, "v1", "v2")]),
    )
    .expect("first transaction succeeds");
    assert_eq!(first_receipt["status"], "committed");
    let journal_before = fs::read(journal.join("journal.json")).expect("read initial journal");

    let error = run_applet(
        "fs.transaction",
        &apply_args(&journal, &[(&target, "v2", "v3")]),
    )
    .expect_err("reusing existing journal must fail");
    assert_eq!(error.code, "journal_exists");
    assert_eq!(fs::read_to_string(&target).expect("read target"), "v2");
    assert_eq!(
        fs::read(journal.join("journal.json")).expect("read preserved journal"),
        journal_before
    );
}

#[test]
fn recovery_supports_explicit_rollback_and_recompletion_without_corrupting_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let first = temp.path().join("a.cfg");
    let second = temp.path().join("b.cfg");
    let journal = temp.path().join("journal");
    fs::write(&first, "alpha-before").expect("write first");
    fs::write(&second, "beta-before").expect("write second");

    run_applet(
        "fs.transaction",
        &apply_args(
            &journal,
            &[
                (&first, "alpha-before", "alpha-after"),
                (&second, "beta-before", "beta-after"),
            ],
        ),
    )
    .expect("apply succeeds");

    let rolled_back = run_applet(
        "fs.transaction.recover",
        &recover_args(&journal, "rollback"),
    )
    .expect("rollback succeeds");
    assert_eq!(rolled_back["status"], "rolled_back");
    assert_eq!(
        fs::read_to_string(&first).expect("read first"),
        "alpha-before"
    );
    assert_eq!(
        fs::read_to_string(&second).expect("read second"),
        "beta-before"
    );
    let envelope = read_journal_envelope(&journal);
    assert_eq!(envelope["data"]["state"], "rolled_back");

    let completed = run_applet(
        "fs.transaction.recover",
        &recover_args(&journal, "complete"),
    )
    .expect("re-complete succeeds");
    assert_eq!(completed["status"], "committed");
    assert_eq!(
        fs::read_to_string(&first).expect("read first"),
        "alpha-after"
    );
    assert_eq!(
        fs::read_to_string(&second).expect("read second"),
        "beta-after"
    );
    let envelope = read_journal_envelope(&journal);
    assert_eq!(envelope["data"]["state"], "committed");
    assert!(staging_entries(&journal).is_empty());
}

#[cfg(feature = "failpoints")]
mod failpoint_tests {
    use super::*;
    use flow::applets::AppletErrorKind;
    use std::process::{Command, Output};

    const CHILD_TEST: &str = "failpoint_tests::failpoint_child_entrypoint";
    const ENV_ROOT: &str = "TXN_819_ROOT";
    const ENV_EXPECT: &str = "TXN_819_EXPECT";

    fn spawn_apply_with_failpoint(root: &Path, failpoint: &str, expect_mode: &str) -> Output {
        let exe = std::env::current_exe().expect("current test executable");
        Command::new(exe)
            .args(["--exact", CHILD_TEST, "--nocapture"])
            .env("EXECUTE_FAILPOINT", failpoint)
            .env(ENV_ROOT, root)
            .env(ENV_EXPECT, expect_mode)
            .output()
            .expect("spawn failpoint child test")
    }

    fn setup_two_file_fixture(
        root: &Path,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let first = root.join("first.conf");
        let second = root.join("second.conf");
        let journal = root.join("journal");
        fs::write(&first, "before-1").expect("write first");
        fs::write(&second, "before-2").expect("write second");
        (first, second, journal)
    }

    #[test]
    fn failpoint_child_entrypoint() {
        let Ok(root) = std::env::var(ENV_ROOT) else {
            return;
        };
        let root = Path::new(&root);
        let expect_mode = std::env::var(ENV_EXPECT).expect("expect mode");
        let first = root.join("first.conf");
        let second = root.join("second.conf");
        let journal = root.join("journal");

        let result = run_applet(
            "fs.transaction",
            &apply_args(
                &journal,
                &[
                    (&first, "before-1", "after-1"),
                    (&second, "before-2", "after-2"),
                ],
            ),
        );

        match expect_mode.as_str() {
            "io_error" => {
                let error = result.expect_err("stage sync failure must fail closed");
                assert_eq!(error.code, "io_error", "unexpected error: {error:?}");
                assert_ne!(error.kind, AppletErrorKind::Uncertain);
            }
            "uncertain_publish" => {
                let error = result.expect_err("publish sync failure must report uncertain_effect");
                assert_eq!(
                    error.code, "uncertain_effect",
                    "unexpected error: {error:?}"
                );
                assert_eq!(error.kind, AppletErrorKind::Uncertain);
                assert_eq!(error.exit_status(), 76);
                assert!(
                    error.message.contains("published") && error.message.contains("synced"),
                    "message must explain published-but-unsynced state: {}",
                    error.message
                );
            }
            "uncertain_progress" => {
                let error = result.expect_err("progress sync failure must report uncertain_effect");
                assert_eq!(
                    error.code, "uncertain_effect",
                    "unexpected error: {error:?}"
                );
                assert_eq!(error.kind, AppletErrorKind::Uncertain);
                assert_eq!(error.exit_status(), 76);
                assert!(
                    error.message.contains("published") && error.message.contains("sync"),
                    "message must explain published-but-unsynced progress update: {}",
                    error.message
                );
            }
            "abort" => {
                panic!("abort failpoint should have terminated the child process before returning: {result:?}");
            }
            other => panic!("unknown expect mode: {other}"),
        }
    }

    #[test]
    fn stage_sync_failure_fails_closed_before_publication_and_cleans_stage() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (first, second, journal) = setup_two_file_fixture(temp.path());

        let output = spawn_apply_with_failpoint(
            temp.path(),
            "transaction.journal.stage.sync:1:error",
            "io_error",
        );
        assert!(
            output.status.success(),
            "child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !journal.exists(),
            "stage sync failure must not publish journal"
        );
        assert!(
            staging_entries(temp.path()).is_empty(),
            "unpublished staging directory must be removed"
        );
        assert_eq!(fs::read_to_string(&first).expect("read first"), "before-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );
    }

    #[test]
    fn publish_sync_failure_reports_uncertain_and_keeps_prepared_journal_recoverable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (first, second, journal) = setup_two_file_fixture(temp.path());

        let output = spawn_apply_with_failpoint(
            temp.path(),
            "transaction.journal.publish.sync:1:error",
            "uncertain_publish",
        );
        assert!(
            output.status.success(),
            "child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert!(journal.is_dir(), "published journal must remain on disk");
        let envelope = read_journal_envelope(&journal);
        assert_eq!(envelope["data"]["state"], "prepared");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "before-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );

        // Explicit recovery can complete cleanly, then roll back cleanly.
        let completed = run_applet(
            "fs.transaction.recover",
            &recover_args(&journal, "complete"),
        )
        .expect("recover complete after publish sync failure");
        assert_eq!(completed["status"], "committed");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "after-1");
        assert_eq!(fs::read_to_string(&second).expect("read second"), "after-2");

        let rolled_back = run_applet(
            "fs.transaction.recover",
            &recover_args(&journal, "rollback"),
        )
        .expect("recover rollback after publish sync failure");
        assert_eq!(rolled_back["status"], "rolled_back");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "before-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );
    }

    #[test]
    fn progress_sync_failure_before_first_write_reports_uncertain_and_rolls_back() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (first, second, journal) = setup_two_file_fixture(temp.path());

        // Hit 1 on `transaction.journal.progress.sync` is the `Applying` transition
        // persisted after publication and before any target file changes.
        let output = spawn_apply_with_failpoint(
            temp.path(),
            "transaction.journal.progress.sync:1:error",
            "uncertain_progress",
        );
        assert!(
            output.status.success(),
            "child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let envelope = read_journal_envelope(&journal);
        assert_eq!(envelope["data"]["state"], "applying");
        assert!(staging_entries(&journal).is_empty());
        assert_eq!(fs::read_to_string(&first).expect("read first"), "before-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );

        let rolled_back = run_applet(
            "fs.transaction.recover",
            &recover_args(&journal, "rollback"),
        )
        .expect("recover rollback after applying progress sync failure");
        assert_eq!(rolled_back["status"], "rolled_back");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "before-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );
        assert_eq!(
            read_journal_envelope(&journal)["data"]["state"],
            "rolled_back"
        );
    }

    #[test]
    fn progress_sync_failure_after_first_target_update_recovers_consistently() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (first, second, journal) = setup_two_file_fixture(temp.path());

        // On `transaction.journal.progress.sync`:
        //   1 = TransactionState::Applying
        //   2 = entries[0].state = Applying
        //   3 = entries[0].state = Applied (after first target was replaced)
        let output = spawn_apply_with_failpoint(
            temp.path(),
            "transaction.journal.progress.sync:3:error",
            "uncertain_progress",
        );
        assert!(
            output.status.success(),
            "child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let envelope = read_journal_envelope(&journal);
        assert_eq!(envelope["data"]["state"], "applying");
        assert_eq!(envelope["data"]["entries"][0]["state"], "applied");
        assert_eq!(envelope["data"]["entries"][1]["state"], "pending");
        assert!(staging_entries(&journal).is_empty());
        assert_eq!(fs::read_to_string(&first).expect("read first"), "after-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );

        // Recovering forward applies the second target and commits.
        let completed = run_applet(
            "fs.transaction.recover",
            &recover_args(&journal, "complete"),
        )
        .expect("recover complete after mid-batch progress sync failure");
        assert_eq!(completed["status"], "committed");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "after-1");
        assert_eq!(fs::read_to_string(&second).expect("read second"), "after-2");

        // Rolling back from the same journal restores both targets.
        let rolled_back = run_applet(
            "fs.transaction.recover",
            &recover_args(&journal, "rollback"),
        )
        .expect("recover rollback after completion");
        assert_eq!(rolled_back["status"], "rolled_back");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "before-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );
    }

    #[test]
    fn progress_sync_failure_on_final_commit_reports_uncertain_not_committed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (first, second, journal) = setup_two_file_fixture(temp.path());

        // For 2 entries:
        //   1 = TransactionState::Applying
        //   2 = entries[0] Applying
        //   3 = entries[0] Applied
        //   4 = entries[1] Applying
        //   5 = entries[1] Applied
        //   6 = TransactionState::Committed
        let output = spawn_apply_with_failpoint(
            temp.path(),
            "transaction.journal.progress.sync:6:error",
            "uncertain_progress",
        );
        assert!(
            output.status.success(),
            "child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let envelope = read_journal_envelope(&journal);
        assert_eq!(envelope["data"]["state"], "committed");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "after-1");
        assert_eq!(fs::read_to_string(&second).expect("read second"), "after-2");

        // Explicit recovery still succeeds idempotently against the checksummed journal.
        let completed = run_applet(
            "fs.transaction.recover",
            &recover_args(&journal, "complete"),
        )
        .expect("recover complete after final commit sync failure");
        assert_eq!(completed["status"], "committed");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "after-1");
        assert_eq!(fs::read_to_string(&second).expect("read second"), "after-2");
    }

    #[test]
    fn abort_before_progress_sync_leaves_journal_recoverable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (first, second, journal) = setup_two_file_fixture(temp.path());

        let output = spawn_apply_with_failpoint(
            temp.path(),
            "transaction.journal.progress.sync:3:abort",
            "abort",
        );
        assert!(
            !output.status.success(),
            "abort failpoint must terminate child abnormally"
        );

        let envelope = read_journal_envelope(&journal);
        assert_eq!(envelope["data"]["state"], "applying");
        assert_eq!(envelope["data"]["entries"][0]["state"], "applied");
        assert_eq!(envelope["data"]["entries"][1]["state"], "pending");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "after-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );

        let rolled_back = run_applet(
            "fs.transaction.recover",
            &recover_args(&journal, "rollback"),
        )
        .expect("recover rollback after aborted progress sync");
        assert_eq!(rolled_back["status"], "rolled_back");
        assert_eq!(fs::read_to_string(&first).expect("read first"), "before-1");
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "before-2"
        );
    }
}
