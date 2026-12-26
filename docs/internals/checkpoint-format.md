# Checkpoint format internals

This document records the on-disk representation used by checkpoint recovery. It is implementation reference material; program authors should use the [runtime recovery guide](../runtime-reference.md#recover-after-a-failure).

### Journal versions

The checkpoint journal is versioned, and `execute checkpoint status DIR [--json]`
reads it without taking the lock or running anything. Version 1 is the legacy
format; version 2 kept completed nodes inline in `journal.json`; version 3 moved them to the
append-only `completed.jsonl` log, so a persist no longer rewrites every earlier
node; version 4 added `elements.jsonl`; version 5 added the `graph` mode for
[finite graphs](../graph.md#checkpoints), with its own `graph.jsonl`; **version 6**
is the current version and marks the in-flight node's element kind (`for_each`
or `parallel_for_each`) so `resolve` and resume scope element decisions without
the program. A build reads program journals 1 through 6 (graph journals 5 and 6,
whose bodies are identical); a missing marker is a pre-marking journal and
fails closed where the kind matters. A journal written by a newer build is
refused by an older one. Program and graph journals refuse each other.

Input digests recorded for resume are a keyed HMAC under a per-user key,
so a low-entropy input cannot be guessed from a journal. A journal written before the
keyed digest matches its unkeyed digest once and is then rewritten with the keyed
one; a keyed journal never matches the unkeyed digest. See
[threat model H11](../threat-model.md).

Checkpoint directories contain private outputs and named values (0700 directories,
0600 files), checksummed state, and an exclusive writer lock. They are local trusted
state, not a sandbox or an encrypted secrets store. Keep them until recovery is
complete; choose a separate directory for each execution.

### Resolutions log

`execute checkpoint resolve` appends one JSON object per line to the append-only
`resolutions.jsonl` beside the journal (version 1 records; unknown versions are
refused). A record carries the node step id, an optional 0-based element index, the
`committed` or `retry` decision, the plaintext reason, the actor identity, Unix
time, and, for `committed` only, the hex-encoded output, the bindings, and the
element fingerprint captured from the element log's begin record. The actor is
`uid:<euid>` with the claimed login name as display-only text on Unix, the
process-token `sid:S-...` with the environment name the same way on Windows, and
`unverified:<name>` elsewhere, so a spoofed `USER` cannot impersonate another
user; older bare-name records still read. The reason is operator-supplied
plaintext shown by status, so it must never carry secrets; committed output and
bindings may hold secrets and stay in the 0600 checkpoint as resume evidence,
never printed by status or resolve. The running program holds the checkpoint's
exclusive `lock` for the whole resume and resolve holds the same lock across
validation and append, so concurrent resolves for one item fail closed (one
records, the other is refused as locked or duplicate) instead of both appending,
and a resume in progress makes resolve fail with `locked`. Status probes the
lock without creating it. Reads are line-bounded; a torn final line, a malformed
line, or a duplicate node/element key refuses every resume and status until the
operator removes only the damaged line or the torn trailing bytes. The error
names how many valid records precede the damage and which line is damaged, and
status wraps it with the checkpoint status, in-flight step, and lock state.
Element nodes take only per-element records; a node-level record authorizes
nothing there, and a checkpoint that predates the version 6 element marker
refuses node-level records because a plain node cannot be told from a loop
killed before its first begin. Parallel (`parallel for each`) elements resolve
as `retry` only; `committed` is refused at resolve and at resume because the
record cannot reproduce their value, stderr and outcome. Files are created 0600
and the log is fsynced on append. Status reports only the who/when/why view;
output, bindings and fingerprints stay in the checkpoint as resume evidence.
Run records (`show-run`) carry no checkpoint pointer and never reference this
log; there is no revoke tool, so refused records require manual line removal
with an owner-controlled editor while keeping the file 0600.

The runtime rejects symlinks at the requested checkpoint
and blob directory leaves, including a trailing `/` or `/.` on the requested
checkpoint path. Lock, journal and blob files must be regular files; opens use
`O_NOFOLLOW` and descriptor checks, with nonblocking opens to reject substituted
FIFOs without waiting for a peer. These changes prevent following those symlink
leaves or changing their targets' permissions. Parent aliases remain supported
(for example macOS temporary-directory aliases), so use an owner-controlled
parent directory. This does not pin every ancestor with directory descriptors,
exclude hard links, enforce capabilities or make concurrent hostile filesystem
replacement safe.

### macOS power-loss flush guarantees

On macOS, ordinary `fsync(2)` / `fdatasync` can leave writes in volatile drive
caches and permit reordering across power loss (Apple's archived `fsync(2)`
manual). To match the checkpoint recovery model, core checkpoint flushes in
`src/runtime/checkpoint.rs` and `src/runtime/checkpoint/elements.rs` route
through `sync_unix_file` in `src/platform/publish.rs`, which calls
`fcntl(fd, F_FULLFSYNC, 0)` on macOS (retrying `EINTR`) and `sync_data` /
`sync_all` on other Unix targets.

#### Flush contract and ordering

Every durability barrier in the program checkpoint path uses `F_FULLFSYNC` on
macOS rather than assuming one flush covers all layers:

- **Files and blobs (`atomic_write`, `atomic_write_pinned`)**: temporary file
  bytes are flushed with `F_FULLFSYNC` before `renameat`, and the pinned parent
  directory descriptor is flushed with `F_FULLFSYNC` after `renameat`.
- **Journal publication (`write_envelope`)**: the staged `journal.json`
  temporary file is flushed with `F_FULLFSYNC` before `renameat`, after any
  pending element log commits are flushed; the checkpoint directory descriptor
  is flushed with `F_FULLFSYNC` after `renameat`.
- **Completed-node log (`completed.jsonl`)**: appended lines are flushed with
  `F_FULLFSYNC` before `journal.json` is written and renamed. When
  `completed.jsonl` is first created, its directory entry is made durable by the
  subsequent `journal.json` publication's directory flush.
- **Element log (`elements.jsonl`)**: creating the log flushes the checkpoint
  directory descriptor with `F_FULLFSYNC` before any `begin` record is written;
  each durable `begin` record, periodic commit sync, pre-journal
  `sync_elements`, and log reset truncation flushes `elements.jsonl` with
  `F_FULLFSYNC`.
- **Directory creation and open recovery**: `open_or_create_directory_tree`
  flushes parent directories after `mkdirat`; opening/resuming flushes
  `blobs/` and the checkpoint root descriptor with `F_FULLFSYNC`.
- **`sync_directory`**: used by checkpoint recovery and sibling modules
  (`graph.rs`, `resolutions.rs`) for directory flushes; on macOS it opens the
  directory and calls `F_FULLFSYNC`.

If a post-rename directory `F_FULLFSYNC` fails, the temporary file has already
been renamed onto the target path; the error reports the directory and target
so the caller does not treat the write as cleanly rolled back.

#### Unsupported filesystems and fail-closed behavior

There is no silent degraded fallback from `F_FULLFSYNC` to weaker `fsync` on
macOS:

- If `fcntl(fd, F_FULLFSYNC, 0)` returns `ENOTSUP`, `EOPNOTSUPP`, `EINVAL`, or
  `ENOTTY`, the call fails closed with `DurableSyncError::FullFsyncUnsupported`
  (naming the target kind — `file data`, `file`, or `directory` — and advising
  a local APFS or HFS+ volume).
- Any other failure (such as `EIO`, `EBADF`, `ENOSPC`, or `EROFS`) fails with
  `DurableSyncError::FullFsyncFailed`.

Local **APFS** and **HFS+** volumes generally implement `F_FULLFSYNC` on both
regular files and directory descriptors. External USB/Thunderbolt drives,
FAT/exFAT volumes, disk images, FUSE mounts, and network shares (SMB/NFS) may
return `ENOTSUP`, `EOPNOTSUPP`, `EINVAL`, or `ENOTTY`, or may acknowledge the
command without enforcing a true media barrier.

#### Remaining scope and verification limits

- **Outside this change's file scope**: `src/runtime/checkpoint/resolutions.rs`
  (`resolutions.jsonl` append) and `src/runtime/checkpoint/graph.rs`
  (`graph.jsonl` append) still call plain `sync_all` / `sync_data` on their file
  descriptors, though their directory syncs already route through
  `checkpoint::sync_directory`.
- **Unit/policy tests vs. hardware proof**: automated tests verify the
  `F_FULLFSYNC` policy, fail-closed errno classification, `fsync` vs.
  `F_FULLFSYNC` error distinction, and checkpoint flush ordering via injectable
  backends and native calls. Calling `F_FULLFSYNC` and receiving `0` proves the
  OS barrier call succeeded, **not** that specific SSD/controller/enclosure
  firmware honors write-cache flushes across real power loss. End-to-end
  power-loss proof requires hard-reset testing on target macOS hardware and
  volumes.
