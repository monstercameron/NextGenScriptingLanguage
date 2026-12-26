//! Issue #754: a repair holds the checkpoint lock from read through commit, so a
//! second repair of the same checkpoint is refused while the first holds it, and
//! a plan whose program has changed is refused before anything is written.
//!
//! The repair CLI lives in the binary crate, so these tests drive the public
//! `flow::repair` API that the CLI calls, in the same order: acquire the lock,
//! plan, check the program is unchanged, then commit.
#![cfg(feature = "records")]

use flow::manifest::Registry;
use flow::repair::{self, Operation};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

const SOURCE: &str = "run \"false\"\n";
const OPERATION: &str = "replace-command 1 run \"true\"";

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn plan_for(source: &str, path: &Path, operation: &str) -> repair::Plan {
    let operations = [Operation::parse(operation).unwrap()];
    let boundary = repair::boundary_line_at(source, Some(path), 0).unwrap();
    repair::apply_all_at(
        source,
        Some(path),
        &operations,
        boundary,
        &Registry::default(),
    )
    .unwrap()
}

fn audit_lines(checkpoint: &Path) -> Vec<serde_json::Value> {
    let log = checkpoint.join(repair::REPAIRS_FILE);
    match fs::read_to_string(&log) {
        Ok(text) => text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn a_second_repair_is_refused_while_the_first_holds_the_checkpoint_lock() {
    let work = tempfile::tempdir().unwrap();
    let checkpoint = work.path().join("checkpoint");
    fs::create_dir(&checkpoint).unwrap();
    let program = work.path().join("main.program");
    fs::write(&program, SOURCE).unwrap();

    // The first repair takes the lock before it reads the program.
    let first = repair::acquire_repair_lock(&checkpoint).unwrap();

    // A second repair, or a resume, of the same checkpoint must be refused with
    // the busy diagnostic while the first holds the lock.
    let error = repair::acquire_repair_lock(&checkpoint)
        .err()
        .expect("a second repair must be refused while the lock is held");
    assert!(format!("{error:#}").contains("locked"), "{error:#}");

    // The refused repair wrote nothing: the program and the audit log are unchanged.
    assert_eq!(fs::read_to_string(&program).unwrap(), SOURCE);
    assert!(audit_lines(&checkpoint).is_empty());
    assert!(!checkpoint.join(repair::REPAIRS_FILE).exists());

    // After the first repair releases the lock, the next repair can take it.
    drop(first);
    let second = repair::acquire_repair_lock(&checkpoint);
    assert!(second.is_ok(), "the lock must be free after release");
}

#[test]
fn a_committed_repair_records_one_sequence_with_matching_source_hashes() {
    let work = tempfile::tempdir().unwrap();
    let checkpoint = work.path().join("checkpoint");
    fs::create_dir(&checkpoint).unwrap();
    let program = work.path().join("main.program");
    fs::write(&program, SOURCE).unwrap();

    let lock = repair::acquire_repair_lock(&checkpoint).unwrap();
    let plan = plan_for(SOURCE, &program, OPERATION);
    repair::ensure_program_unchanged(&program, &plan).unwrap();
    let sequence = repair::commit(&checkpoint, &program, &plan, OPERATION).unwrap();
    drop(lock);

    assert_eq!(sequence, 1);
    let records = audit_lines(&checkpoint);
    assert_eq!(records.len(), 1, "exactly one audit entry: {records:?}");
    let record = &records[0];
    assert_eq!(record["sequence"], 1);
    assert_eq!(record["before_sha256"], sha(SOURCE.as_bytes()));
    assert_eq!(record["after_sha256"], sha(plan.after.as_bytes()));
    assert_eq!(record["operation"], OPERATION);
    // The installed program is exactly the text the audit names as after.
    assert_eq!(
        fs::read(&program).unwrap(),
        plan.after.as_bytes(),
        "the program must hold the recorded after text"
    );
    // The before copy is stored under the before hash.
    let copy = checkpoint
        .join(repair::REPAIR_COPIES_DIR)
        .join(format!("{}.program", sha(SOURCE.as_bytes())));
    assert_eq!(fs::read_to_string(&copy).unwrap(), SOURCE);

    // A second repair, planned from the new program, chains onto the first: its
    // sequence is 2 and its before hash is the first repair's after hash.
    let lock = repair::acquire_repair_lock(&checkpoint).unwrap();
    let current = fs::read_to_string(&program).unwrap();
    let second_operation = "replace-command 1 run \"echo\"";
    let next = plan_for(&current, &program, second_operation);
    repair::ensure_program_unchanged(&program, &next).unwrap();
    let sequence = repair::commit(&checkpoint, &program, &next, second_operation).unwrap();
    drop(lock);
    assert_eq!(sequence, 2);
    let records = audit_lines(&checkpoint);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["sequence"], 2);
    assert_eq!(records[1]["before_sha256"], records[0]["after_sha256"]);
}

#[test]
fn a_stale_plan_is_refused_before_anything_is_written() {
    let work = tempfile::tempdir().unwrap();
    let checkpoint = work.path().join("checkpoint");
    fs::create_dir(&checkpoint).unwrap();
    let program = work.path().join("main.program");
    fs::write(&program, SOURCE).unwrap();

    let lock = repair::acquire_repair_lock(&checkpoint).unwrap();
    let plan = plan_for(SOURCE, &program, OPERATION);

    // The program changes after the plan was made from it.
    let edited = "run \"echo\"\n";
    fs::write(&program, edited).unwrap();

    let error = repair::ensure_program_unchanged(&program, &plan)
        .expect_err("a stale plan must be refused");
    assert!(format!("{error:#}").contains("changed"), "{error:#}");
    drop(lock);

    // Nothing was written: the edited program is kept and no audit entry or
    // before copy was made.
    assert_eq!(fs::read_to_string(&program).unwrap(), edited);
    assert!(audit_lines(&checkpoint).is_empty());
    assert!(!checkpoint.join(repair::REPAIR_COPIES_DIR).exists());
}

fn repair_temps(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".repair-tmp"))
        })
        .collect()
}

fn assert_valid_audit_chain(checkpoint: &Path, program: &Path, initial_source: &str, count: usize) {
    let records = audit_lines(checkpoint);
    assert_eq!(records.len(), count, "unexpected audit count: {records:?}");
    let mut expected_before = sha(initial_source.as_bytes());
    for (index, record) in records.iter().enumerate() {
        let sequence = index + 1;
        assert_eq!(record["sequence"], sequence, "{record:?}");
        assert_eq!(record["before_sha256"], expected_before, "{record:?}");
        let copy = checkpoint
            .join(repair::REPAIR_COPIES_DIR)
            .join(format!("{expected_before}.program"));
        let copy_bytes = fs::read(&copy).unwrap();
        assert_eq!(sha(&copy_bytes), expected_before, "{copy:?}");
        expected_before = record["after_sha256"].as_str().unwrap().to_owned();
    }
    let final_bytes = fs::read(program).unwrap();
    assert_eq!(sha(&final_bytes), expected_before);
    assert!(repair_temps(program.parent().unwrap()).is_empty());
}

#[test]
fn concurrent_repairs_serialize_deterministically_with_barrier() {
    let work = tempfile::tempdir().unwrap();
    let checkpoint = work.path().join("checkpoint");
    fs::create_dir(&checkpoint).unwrap();
    let program = work.path().join("main.program");
    fs::write(&program, SOURCE).unwrap();

    let locked = Arc::new(Barrier::new(2));
    let tried = Arc::new(Barrier::new(2));
    let released = Arc::new(Barrier::new(2));

    let (first_seq, second_seq) = std::thread::scope(|scope| {
        let first_checkpoint = &checkpoint;
        let first_program = &program;
        let first_locked = Arc::clone(&locked);
        let first_tried = Arc::clone(&tried);
        let first_released = Arc::clone(&released);
        let first = scope.spawn(move || {
            let lock = repair::acquire_repair_lock(first_checkpoint).unwrap();
            let current = fs::read_to_string(first_program).unwrap();
            let op = "replace-command 1 run \"printf\" with arguments [\"first\"]";
            let plan = plan_for(&current, first_program, op);
            first_locked.wait();
            first_tried.wait();
            repair::ensure_program_unchanged(first_program, &plan).unwrap();
            let sequence = repair::commit(first_checkpoint, first_program, &plan, op).unwrap();
            drop(lock);
            first_released.wait();
            sequence
        });

        let second_checkpoint = &checkpoint;
        let second_program = &program;
        let second = scope.spawn(move || {
            locked.wait();
            let error = repair::acquire_repair_lock(second_checkpoint)
                .err()
                .expect("second repair must fail while first holds the lock");
            assert!(format!("{error:#}").contains("locked"), "{error:#}");
            assert_eq!(fs::read_to_string(second_program).unwrap(), SOURCE);
            assert!(audit_lines(second_checkpoint).is_empty());
            tried.wait();

            released.wait();
            let lock = repair::acquire_repair_lock(second_checkpoint).unwrap();
            let current = fs::read_to_string(second_program).unwrap();
            let op = "replace-command 1 run \"printf\" with arguments [\"second\"]";
            let plan = plan_for(&current, second_program, op);
            repair::ensure_program_unchanged(second_program, &plan).unwrap();
            let sequence = repair::commit(second_checkpoint, second_program, &plan, op).unwrap();
            drop(lock);
            sequence
        });

        (first.join().unwrap(), second.join().unwrap())
    });

    assert_eq!((first_seq, second_seq), (1, 2));
    assert_valid_audit_chain(&checkpoint, &program, SOURCE, 2);
}

#[test]
fn concurrent_repair_burst_keeps_audit_chain_and_source_consistent() {
    let work = tempfile::tempdir().unwrap();
    let checkpoint = work.path().join("checkpoint");
    fs::create_dir(&checkpoint).unwrap();
    let program = work.path().join("main.program");
    fs::write(&program, SOURCE).unwrap();

    const WORKERS: usize = 6;
    let start = Arc::new(Barrier::new(WORKERS));
    let mut sequences = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..WORKERS)
            .map(|worker| {
                let start = Arc::clone(&start);
                let checkpoint = &checkpoint;
                let program = &program;
                scope.spawn(move || {
                    let op = format!(
                        "replace-command 1 run \"printf\" with arguments [\"worker-{worker}\"]"
                    );
                    start.wait();
                    match repair::acquire_repair_lock(checkpoint) {
                        Ok(lock) => {
                            let current = fs::read_to_string(program).unwrap();
                            let plan = plan_for(&current, program, &op);
                            repair::ensure_program_unchanged(program, &plan).unwrap();
                            let sequence = repair::commit(checkpoint, program, &plan, &op).unwrap();
                            drop(lock);
                            Some(sequence)
                        }
                        Err(error) => {
                            assert!(format!("{error:#}").contains("locked"), "{error:#}");
                            None
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            if let Some(sequence) = handle.join().unwrap() {
                sequences.push(sequence);
            }
        }
    });

    assert!(
        !sequences.is_empty(),
        "at least one concurrent repair must succeed"
    );
    sequences.sort_unstable();
    let expected: Vec<usize> = (1..=sequences.len()).collect();
    assert_eq!(sequences, expected);
    assert_valid_audit_chain(&checkpoint, &program, SOURCE, sequences.len());
}

#[cfg(unix)]
mod repair_vs_resume {
    use super::*;
    use std::ffi::CString;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Output, Stdio};

    fn make_fifo(path: &Path) {
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated string kept alive for the
        // duration of the call; `mkfifo` only reads the pathname pointer.
        let result = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );
    }

    fn execute(work: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(work)
            .args(args)
            .output()
            .unwrap()
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    struct HookFixture {
        _work: tempfile::TempDir,
        program: PathBuf,
        checkpoint: PathBuf,
        mode_file: PathBuf,
        ready_fifo: PathBuf,
        release_fifo: PathBuf,
    }

    impl HookFixture {
        fn new() -> Self {
            let work = tempfile::tempdir().unwrap();
            let checkpoint = work.path().join("ckpt");
            let mode_file = work.path().join("resume.mode");
            let ready_fifo = work.path().join("ready.fifo");
            let release_fifo = work.path().join("release.fifo");
            make_fifo(&ready_fifo);
            make_fifo(&release_fifo);

            let hook = work.path().join("hook.sh");
            fs::write(
                &hook,
                "#!/bin/sh\nif [ ! -f \"$1\" ]; then\n  exit 1\nfi\nprintf 'ready\\n' > \"$2\"\nIFS= read -r _ < \"$3\"\nprintf 'done\\n'\n",
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

            let program = work.path().join("main.program");
            let source = format!(
                "run \"true\"\nrun {} with arguments [{}, {}, {}]\nrun \"true\"\n",
                serde_json::to_string(hook.to_str().unwrap()).unwrap(),
                serde_json::to_string(mode_file.to_str().unwrap()).unwrap(),
                serde_json::to_string(ready_fifo.to_str().unwrap()).unwrap(),
                serde_json::to_string(release_fifo.to_str().unwrap()).unwrap(),
            );
            fs::write(&program, source).unwrap();

            let initial = execute(
                work.path(),
                &[
                    "run",
                    program.to_str().unwrap(),
                    "--checkpoint",
                    checkpoint.to_str().unwrap(),
                ],
            );
            assert!(!initial.status.success(), "initial run must fail at line 2");
            assert!(
                checkpoint.join("journal.json").is_file(),
                "{}",
                text(&initial.stderr)
            );

            Self {
                _work: work,
                program,
                checkpoint,
                mode_file,
                ready_fifo,
                release_fifo,
            }
        }

        fn work(&self) -> &Path {
            self._work.path()
        }
    }

    #[test]
    fn live_resume_refuses_concurrent_repair_until_finished() {
        let fixture = HookFixture::new();
        let program_before = fs::read_to_string(&fixture.program).unwrap();
        fs::write(&fixture.mode_file, "block\n").unwrap();

        let resume = Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(fixture.work())
            .args([
                "resume",
                fixture.program.to_str().unwrap(),
                "--checkpoint",
                fixture.checkpoint.to_str().unwrap(),
                "--retry-uncertain",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        // Wait deterministically until step 2 is actively executing under the
        // checkpoint lock.
        let mut ready = BufReader::new(fs::File::open(&fixture.ready_fifo).unwrap());
        let mut line = String::new();
        ready.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");

        let lock_error = repair::acquire_repair_lock(&fixture.checkpoint)
            .err()
            .expect("repair lock must fail while resume holds the checkpoint lock");
        assert!(
            format!("{lock_error:#}").contains("locked"),
            "{lock_error:#}"
        );

        let repaired = execute(
            fixture.work(),
            &[
                "repair",
                fixture.checkpoint.to_str().unwrap(),
                "--op",
                "replace-command 2 run \"true\"",
            ],
        );
        assert!(
            !repaired.status.success(),
            "concurrent repair must be refused"
        );
        assert!(
            text(&repaired.stderr).contains("locked"),
            "unexpected stderr: {}",
            text(&repaired.stderr)
        );
        assert_eq!(
            fs::read_to_string(&fixture.program).unwrap(),
            program_before
        );
        assert!(!fixture.checkpoint.join(repair::REPAIRS_FILE).exists());
        assert!(repair_temps(fixture.work()).is_empty());

        // Dry run takes no lock and writes nothing; it reports the checkpoint as
        // running rather than failing with a busy lock error.
        let dry_run = execute(
            fixture.work(),
            &[
                "repair",
                fixture.checkpoint.to_str().unwrap(),
                "--op",
                "replace-command 2 run \"true\"",
                "--dry-run",
            ],
        );
        assert!(!dry_run.status.success());
        assert!(
            text(&dry_run.stderr).contains("running"),
            "dry run should inspect status without locking: {}",
            text(&dry_run.stderr)
        );
        assert_eq!(
            fs::read_to_string(&fixture.program).unwrap(),
            program_before
        );
        assert!(!fixture.checkpoint.join(repair::REPAIRS_FILE).exists());

        // Release step 2 and confirm resume completes cleanly.
        let mut release = fs::File::create(&fixture.release_fifo).unwrap();
        release.write_all(b"go\n").unwrap();
        drop(release);

        let finished = resume.wait_with_output().unwrap();
        assert!(
            finished.status.success(),
            "resume should succeed after release: {}",
            text(&finished.stderr)
        );
        let completed = repair::repairable_program(&fixture.checkpoint)
            .expect_err("completed checkpoint cannot be repaired");
        assert!(
            format!("{completed:#}").contains("completed"),
            "{completed:#}"
        );
        assert!(!fixture.checkpoint.join(repair::REPAIRS_FILE).exists());
    }

    #[test]
    fn repair_lock_refuses_concurrent_resume_until_released() {
        let fixture = HookFixture::new();
        let program_before = fs::read_to_string(&fixture.program).unwrap();

        let lock = repair::acquire_repair_lock(&fixture.checkpoint).unwrap();

        let refused_resume = execute(
            fixture.work(),
            &[
                "resume",
                fixture.program.to_str().unwrap(),
                "--checkpoint",
                fixture.checkpoint.to_str().unwrap(),
                "--retry-uncertain",
            ],
        );
        assert!(
            !refused_resume.status.success(),
            "resume must be refused while repair holds the checkpoint lock"
        );
        assert!(
            text(&refused_resume.stderr).contains("locked"),
            "unexpected stderr: {}",
            text(&refused_resume.stderr)
        );

        // Dry run writes nothing and takes no lock, so it still succeeds while
        // the lock is held.
        let dry_run = execute(
            fixture.work(),
            &[
                "repair",
                fixture.checkpoint.to_str().unwrap(),
                "--op",
                "replace-command 2 run \"true\"",
                "--dry-run",
            ],
        );
        assert!(dry_run.status.success(), "{}", text(&dry_run.stderr));
        assert!(text(&dry_run.stdout).contains("dry run: nothing was written"));
        assert_eq!(
            fs::read_to_string(&fixture.program).unwrap(),
            program_before
        );
        assert!(!fixture.checkpoint.join(repair::REPAIRS_FILE).exists());

        drop(lock);

        let repaired = execute(
            fixture.work(),
            &[
                "repair",
                fixture.checkpoint.to_str().unwrap(),
                "--op",
                "replace-command 2 run \"true\"",
            ],
        );
        assert!(repaired.status.success(), "{}", text(&repaired.stderr));
        assert_valid_audit_chain(&fixture.checkpoint, &fixture.program, &program_before, 1);

        let resumed = execute(
            fixture.work(),
            &[
                "resume",
                fixture.program.to_str().unwrap(),
                "--checkpoint",
                fixture.checkpoint.to_str().unwrap(),
                "--retry-uncertain",
            ],
        );
        assert!(resumed.status.success(), "{}", text(&resumed.stderr));
    }
}
