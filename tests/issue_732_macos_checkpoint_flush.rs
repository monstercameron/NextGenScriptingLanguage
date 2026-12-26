//! Contract tests for issue #732: macOS checkpoint power-loss flush guarantees.
//!
//! Includes `src/platform/publish.rs` directly (matching `tests/worker_backend.rs`)
//! so the durable-sync policy tested here is the exact source compiled into the
//! runtime.

#[path = "../src/platform/publish.rs"]
#[allow(dead_code)]
mod publish;

use publish::{
    sync_with_policy, DurableSyncBackend, DurableSyncError, DurableSyncOutcome, SyncTarget,
};
use std::cell::RefCell;
use std::io;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    FullFsync,
    Fsync(SyncTarget),
}

struct RecordingSync {
    calls: RefCell<Vec<Call>>,
    full_fsync_error: RefCell<Option<io::Error>>,
    fsync_error: RefCell<Option<io::Error>>,
}

impl RecordingSync {
    fn ok() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            full_fsync_error: RefCell::new(None),
            fsync_error: RefCell::new(None),
        }
    }

    fn with_full_fsync_error(error: io::Error) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            full_fsync_error: RefCell::new(Some(error)),
            fsync_error: RefCell::new(None),
        }
    }

    fn with_fsync_error(error: io::Error) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            full_fsync_error: RefCell::new(None),
            fsync_error: RefCell::new(Some(error)),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.borrow().clone()
    }
}

impl DurableSyncBackend for RecordingSync {
    fn full_fsync(&self) -> io::Result<()> {
        self.calls.borrow_mut().push(Call::FullFsync);
        match self.full_fsync_error.borrow_mut().take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn fsync(&self, target: SyncTarget) -> io::Result<()> {
        self.calls.borrow_mut().push(Call::Fsync(target));
        match self.fsync_error.borrow_mut().take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[test]
fn macos_policy_uses_full_fsync_for_all_targets() {
    for target in [
        SyncTarget::FileData,
        SyncTarget::File,
        SyncTarget::Directory,
    ] {
        let backend = RecordingSync::ok();
        let outcome = sync_with_policy(&backend, target, true, |_| false).unwrap();
        assert_eq!(outcome, DurableSyncOutcome::FullFsync);
        assert_eq!(backend.calls(), vec![Call::FullFsync]);
    }
}

#[test]
fn macos_policy_fails_closed_on_unsupported_errnos_without_fsync_fallback() {
    // Representative Darwin errnos: ENOTSUP (45), EOPNOTSUPP (102), EINVAL (22), ENOTTY (25).
    for errno in [45, 102, 22, 25] {
        for target in [
            SyncTarget::FileData,
            SyncTarget::File,
            SyncTarget::Directory,
        ] {
            let backend = RecordingSync::with_full_fsync_error(io::Error::from_raw_os_error(errno));
            let err = sync_with_policy(&backend, target, true, |code| {
                [45, 102, 22, 25].contains(&code)
            })
            .unwrap_err();

            assert!(err.is_fullfsync_unsupported());
            assert_eq!(err.target(), target);
            assert!(matches!(err, DurableSyncError::FullFsyncUnsupported { .. }));
            // Must never degrade silently to ordinary fsync.
            assert_eq!(backend.calls(), vec![Call::FullFsync]);

            let message = err.to_string();
            assert!(message.contains("F_FULLFSYNC"), "message={message}");
            assert!(message.contains(target.label()), "message={message}");
            assert!(message.contains("APFS"), "message={message}");
            assert!(message.contains("fails closed"), "message={message}");

            let expected_kind = err.io_kind();
            let io_err: io::Error = err.into();
            assert_eq!(io_err.kind(), expected_kind);
            let inner = io_err
                .get_ref()
                .and_then(|source| source.downcast_ref::<DurableSyncError>())
                .expect("DurableSyncError preserved in io::Error");
            assert!(inner.is_fullfsync_unsupported());
        }
    }
}

#[test]
fn macos_policy_distinguishes_hard_full_fsync_failures_from_unsupported() {
    let backend = RecordingSync::with_full_fsync_error(io::Error::from_raw_os_error(5));
    let err = sync_with_policy(&backend, SyncTarget::File, true, |code| code == 45).unwrap_err();

    assert!(!err.is_fullfsync_unsupported());
    assert_eq!(err.target(), SyncTarget::File);
    assert!(matches!(err, DurableSyncError::FullFsyncFailed { .. }));
    assert_eq!(backend.calls(), vec![Call::FullFsync]);
    assert!(err.to_string().contains("F_FULLFSYNC failed for file"));
    assert!(std::error::Error::source(&err).is_some());
}

#[test]
fn non_macos_policy_uses_fsync_and_reports_fsync_errors_distinctly() {
    for target in [
        SyncTarget::FileData,
        SyncTarget::File,
        SyncTarget::Directory,
    ] {
        let ok_backend = RecordingSync::ok();
        let outcome = sync_with_policy(&ok_backend, target, false, |_| true).unwrap();
        assert_eq!(outcome, DurableSyncOutcome::Fsync);
        assert_eq!(ok_backend.calls(), vec![Call::Fsync(target)]);

        let err_backend =
            RecordingSync::with_fsync_error(io::Error::new(io::ErrorKind::Other, "disk error"));
        let err = sync_with_policy(&err_backend, target, false, |_| true).unwrap_err();
        assert!(!err.is_fullfsync_unsupported());
        assert_eq!(err.target(), target);
        assert!(matches!(err, DurableSyncError::FsyncFailed { .. }));
        assert_eq!(err_backend.calls(), vec![Call::Fsync(target)]);
        assert!(err.to_string().contains("fsync failed for"));
    }
}

#[cfg(unix)]
#[test]
fn unix_errno_classification_matches_unsupported_contract() {
    for unsupported in [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EINVAL, libc::ENOTTY] {
        assert!(
            publish::is_fullfsync_unsupported_errno(unsupported),
            "errno {unsupported} should classify as unsupported"
        );
    }
    for hard_error in [
        libc::EIO,
        libc::EBADF,
        libc::ENOSPC,
        libc::EROFS,
        libc::EINTR,
    ] {
        assert!(
            !publish::is_fullfsync_unsupported_errno(hard_error),
            "errno {hard_error} must not classify as unsupported"
        );
    }
}

#[cfg(unix)]
#[test]
fn native_sync_unix_file_matches_platform_contract_for_file_and_directory() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("journal.json");
    std::fs::write(&file_path, br#"{"ok":true}"#).unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file_path)
        .unwrap();
    let dir_handle = std::fs::File::open(dir.path()).unwrap();

    #[cfg(target_os = "macos")]
    let expected = DurableSyncOutcome::FullFsync;
    #[cfg(not(target_os = "macos"))]
    let expected = DurableSyncOutcome::Fsync;

    assert_eq!(
        publish::sync_unix_file(&file, SyncTarget::FileData).unwrap(),
        expected
    );
    assert_eq!(
        publish::sync_unix_file(&file, SyncTarget::File).unwrap(),
        expected
    );
    assert_eq!(
        publish::sync_unix_file(&dir_handle, SyncTarget::Directory).unwrap(),
        expected
    );
}

#[test]
fn checkpoint_flush_ordering_requires_full_fsync_before_publication_on_macos() {
    let events: RefCell<Vec<&'static str>> = RefCell::new(Vec::new());
    let run_sync = |label: &'static str, target: SyncTarget, fail_errno: Option<i32>| {
        let backend = match fail_errno {
            Some(errno) => {
                RecordingSync::with_full_fsync_error(io::Error::from_raw_os_error(errno))
            }
            None => RecordingSync::ok(),
        };
        let outcome = sync_with_policy(&backend, target, true, |code| {
            [45, 102, 22, 25].contains(&code)
        })?;
        assert_eq!(outcome, DurableSyncOutcome::FullFsync);
        events.borrow_mut().push(label);
        Ok::<(), DurableSyncError>(())
    };

    // Happy path: element log dir entry -> element begin -> completed log ->
    // journal staging file -> journal rename -> checkpoint directory entry.
    run_sync("elements_dir_after_create", SyncTarget::Directory, None).unwrap();
    events.borrow_mut().push("elements_begin_write");
    run_sync("elements_begin_sync", SyncTarget::FileData, None).unwrap();
    events.borrow_mut().push("completed_append_write");
    run_sync("completed_append_sync", SyncTarget::FileData, None).unwrap();
    events.borrow_mut().push("journal_tmp_write");
    run_sync("journal_tmp_sync", SyncTarget::File, None).unwrap();
    events.borrow_mut().push("journal_rename");
    run_sync("journal_dir_sync", SyncTarget::Directory, None).unwrap();

    assert_eq!(
        *events.borrow(),
        vec![
            "elements_dir_after_create",
            "elements_begin_write",
            "elements_begin_sync",
            "completed_append_write",
            "completed_append_sync",
            "journal_tmp_write",
            "journal_tmp_sync",
            "journal_rename",
            "journal_dir_sync",
        ]
    );

    // Fault injection: if syncing the staged journal fails with ENOTSUP,
    // rename must not proceed.
    events.borrow_mut().clear();
    events.borrow_mut().push("journal_tmp_write");
    let err = run_sync("journal_tmp_sync", SyncTarget::File, Some(45)).unwrap_err();
    assert!(err.is_fullfsync_unsupported());
    assert_eq!(*events.borrow(), vec!["journal_tmp_write"]);
}
