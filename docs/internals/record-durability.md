# Run record durability internals

This document defines the durability guarantee and finalization ordering for
run records written by `execute run --record DIR` (implementation in
`src/record.rs`). It is implementation reference material for issue #740.

## Completed-record guarantee

A run record is marked complete only when `run.json` is replaced with a document
whose `"finished"` field is `true`. That final marker is the commit point:

- On Unix, before `run.json` with `"finished": true` is created, synced,
  renamed into place, and synced into the record root directory, every
  referenced blob file, the `blobs/` directory entries, the `program.program`
  copy, the `trace.jsonl` contents, and the initial record directory entries
  have completed `sync_all()`.
- On Windows, the same ordering runs for all file contents (`program.program`,
  every blob file, `trace.jsonl`, and the temporary `run.json` before
  `fs::rename`). Windows cannot `fsync` a directory handle, so directory-entry
  durability relies on NTFS journaling rather than an explicit directory sync.
- Any sync error during finalization returns an error from `Recorder::finish`
  (propagated by `src/record_cli.rs` as a non-zero exit) and leaves `run.json`
  at its prior interim document (`"finished": false`, `"steps": 0`).

A record with `"finished": true` must never be treated as a durable completed
marker while `trace.jsonl` or `blobs/` entries remain unsynced ahead of it.

## Finalization ordering invariants

`Recorder::write_run_document_locked` is the only writer of `run.json`, and
`Recorder::finish` is the only caller that passes `finished = true`. The
end-to-end ordering is:

1. **Record start (`Recorder::start`)**:
   - On Unix, `crate::runtime::checkpoint::open_or_create_directory_tree`
     creates any missing directory components (mode `0700`) and calls
     `sync_all()` on each parent directory after `mkdirat`.
   - `program.program` is written and synced (`write_private_at` /
     `write_private`).
   - `trace.jsonl` and `blobs/` are created private (`0600` / `0700`).
   - An interim `run.json` (`"finished": false`, `"steps": 0`) is published
     via `atomic_write_private_at` (on Unix: write temp, `file.sync_all()`,
     `rename_at`, `directory.sync_all()`), which also makes the initial
     `program.program`, `trace.jsonl`, and `blobs/` directory entries durable
     on Unix.
2. **During execution (`Recorder::finished`)**:
   - Each step's new stdout/stderr blobs are written and individually synced
     via `write_private_at` (Unix) or `write_private` (non-Unix).
   - Step and `model_decision` lines are appended to `trace.jsonl` and flushed
     to the OS (`state.trace.flush()`).
   - Interim `run.json` updates (new executable provenance, first truncation,
     loop budget, or checkpoint lineage) always keep `"finished": false` and
     `"steps": 0`.
3. **Finalization (`Recorder::finish` -> `write_run_document_locked(_, true, _)`)**:
   - Redacted `result.output` and `terminal` blobs (when permitted and within
     `MAX_BLOB_BYTES`) are written and individually synced via
     `write_private_at` / `write_private`.
   - `record_mac_for` flushes `state.trace`, reads `program.program`,
     `trace.jsonl`, and every blob listed in `state.blobs_written`, and seals
     the whole record.
   - `sync_completed_record` runs strictly before publishing `run.json`:
     1. `state.trace.flush()?`
     2. `state.trace.get_ref().sync_all().context("syncing record trace")?`
     3. On Unix: `self.blobs_handle.sync_all().context("syncing record blob directory")?`
   - Only after `sync_completed_record` returns `Ok(())` is the final
     `run.json` published:
     - Unix (`atomic_write_private_at`): create private temp file in the
       pinned record directory handle, write JSON bytes, `file.sync_all()`,
       `rename_at` temp over `run.json`, then `directory_handle.sync_all()`.
     - Non-Unix (`atomic_write_private`): write and sync `run.json.tmp` via
       `write_private`, then `fs::rename` over `run.json`.

A retry of `Recorder::finish` after a failure in `sync_completed_record` is safe
because previously written blobs are already tracked in `state.blobs_written`
and synced on disk, `record_mac` is recomputed cleanly, and the finished
marker has not yet been written.

## Reader checks and reuse refusal

`StoredRecord::open`, `show_run_with_key`, and
`check_from_record_usable_with_key` enforce consistency against the commit
point:

- **Torn final trace line**: tolerated only when `run.json["finished"] == false`
  (sets `torn_trace = true`, refused by reuse while remaining inspectable by
  `show-run`). When `run.json["finished"] == true`, a torn final line causes
  `StoredRecord::open` to fail with a `trace.jsonl line N` error.
- **Trace step-count mismatch**: for a finished, untruncated record
  (`finished == true && !truncated`), `StoredRecord::open` sets
  `trace_count_mismatch = true` whenever `run.steps != steps.len()` (whether
  too few or too many step entries; `model_decision` events are skipped).
  `check_from_record_usable_with_key` refuses reuse.
- **Explicitly truncated records**: records with `truncated == true` are
  excluded from `trace_count_mismatch` so they preserve their dedicated
  truncation classification, and are still refused by
  `check_from_record_usable_with_key`.
- **Unfinished records**: any record with `finished != true` is refused by
  `check_from_record_usable_with_key`.
- **Missing or damaged blobs**: `StoredRecord::blob` fails on missing or
  hash-mismatched files under `blobs/<sha256>`. `record_integrity` reports
  `RecordVerification::Untrusted`, `show-run` remains warn-open with
  `record_verified: false` and a populated `record_error`, and
  `check_from_record_usable_with_key` refuses sealed records.

## Fault injection and tests

Two test seams cover finalization ordering without altering default release
behavior:

- Feature-gated failpoints (`--features failpoints`, via `src/failpoint.rs` and
  `EXECUTE_FAILPOINT=NAME:N:ACTION`):
  - `record.finish.trace_sync`: immediately before `trace.sync_all()`.
  - `record.finish.blobs_dir_sync` (Unix only): immediately before
    `blobs_handle.sync_all()`.
- Unit-test thread-locals in `src/record.rs` (`#[cfg(test)]`):
  - `INJECT_TRACE_SYNC_FAILURE`
  - `INJECT_BLOBS_DIR_SYNC_FAILURE` (Unix only)

Coverage lives in `src/record.rs` (`failed_trace_sync_keeps_finished_marker_unpublished`
and `failed_blob_dir_sync_keeps_finished_marker_unpublished`) and
`tests/issue_740_record_sync.rs`. These tests verify ordering and failure
handling at the process/filesystem API boundary; they do not emulate arbitrary
block-device power loss or cache reordering below the filesystem.

## Platform limits

- **Unix**: Full file and directory `sync_all()` ordering is enforced from
  record directory creation through `blobs/` and final `run.json` publication.
  Filesystems or storage hardware that ignore `fsync` barriers or reorder
  flushed writes below the OS contract can still violate durability.
- **Windows**: Directory handles are not `fsync`-able, so entry durability in
  `blobs/` and the record root relies on NTFS journaling rather than explicit
  directory syncs.
- **Other non-Unix targets**: `atomic_write_private` and `write_private` sync
  file contents only; directory-entry durability after power loss depends on
  the underlying OS and filesystem.
- **Trust boundary**: Seals (`record_mac`, `audit_mac`) detect accidental
  corruption and edits made without the per-user key, not a same-user actor
  holding that key.
