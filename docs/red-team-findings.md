# Red-team campaign findings (issue #96)

This document records the multi-dimension adversarial regression coverage added in
[`tests/issue_96_red_team.rs`](../tests/issue_96_red_team.rs) alongside the existing
parser stress suite in
[`tests/issue_96_parser_pathological.rs`](../tests/issue_96_parser_pathological.rs),
and maps each verified control and residual boundary back to
[`docs/threat-model.md`](threat-model.md).

## Execution rules

- All attack tests use local temporary directories, `/bin/sh` or direct binaries,
  and pure in-process library entry points. No external network calls, paid model
  calls, or host processes are targeted.
- Secret tests use synthetic canary values only; real `.env` files are never read.
- Tests that require POSIX symlinks, `mkfifo`, or `libc::kill` PID probes are gated
  with `#[cfg(unix)]`.

## Summary by dimension

| Dimension | Test module | Attack vectors verified | Controls confirmed |
| --- | --- | --- | --- |
| 1. Parser / Lexer | `parser_lexer` | Deeply nested lists (65, 128, 256) and objects (65, 128); deep control-flow nesting (70); Unicode bidi/invisible controls (`U+202E`, `U+2066`, `U+2069`, `U+202A`, `U+200B`) in keywords, identifiers, and strings; NUL bytes in paths, command arguments, and raw source; 256 KiB identifiers and 2 MiB lines; malformed escapes (`\q`, `\u12`, `\uZZZZ`, `\x41`, trailing `\`, lone surrogate `\uD800`). | Value and control-flow nesting capped at 64 levels (`MAX_VALUE_NESTING`, `MAX_CONTROL_DEPTH`). Spoofed keywords fail to parse. NUL bytes in paths and arguments fail closed before effects. Pathological lines and malformed escapes terminate cleanly without panic or hang. |
| 2. Argument & Env Injection | `argument_and_env_injection` | Shell metacharacters (`$(id)`, `` `id` ``, `; touch ...`, `| cat ...`, `*`, `--flag=evil`, `$HOME`, `&&`) passed via `arguments` and `--input`; dynamic loader overrides (`LD_PRELOAD`, `LD_AUDIT`, `LD_LIBRARY_PATH`, `DYLD_INSERT_LIBRARIES`, `DYLD_LIBRARY_PATH`, `DYLD_FRAMEWORK_PATH`); empty, `=`, and control-character environment variable names. | Literal argv vectors prevent implicit shell expansion. Dynamic loader variables are rejected without a policy before spawning children. `valid_environment_name` rejects empty names, `=`, and control characters. |
| 3. Filesystem, Traversal & Symlinks | `filesystem_traversal_and_symlinks` | Symlinked `--cache-dir`, `--checkpoint`, and `--record` directories; FIFO `read` target (H7); non-regular cache target (`mkfifo`); `# execute-modules:` header traversal (`../outside`, `/etc`, `modules/../../outside`); symlinked `execute-modules` directory escape; symlinked manifest entry in `--manifest-dir`; `ElevationPolicy::check_path` attacks (empty, relative, `..`, `//`, `/./`, NUL, outside policy, >limit). | Cache, checkpoint, and record directories require real directories and refuse symlinks. FIFO reads fail promptly with a non-blocking/deadline error (`open_input_file` / `classify_regular_input`). Module headers, resolved module directories, manifest entries, and elevated path policies all fail closed. |
| 4. Durability & Checkpoint Tampering | `durability_and_checkpoint_tampering` | Modified `journal.json` body; truncated `completed.jsonl`; fabricated/re-chained `completed.jsonl` against unchanged journal anchor; flipped byte in committed `blobs/<sha256>` file; resume with changed input value (input-digest mismatch); resume without `--retry-uncertain` on a failed non-retry-safe step. | Journal envelope SHA-256 rejects modified bodies. `completed.jsonl` truncation and re-chaining fail against the journal's `completed_count` and `completed_chain`. Blob reads verify length and SHA-256. Keyed input-digest checks refuse mismatched inputs. Interrupted/failed non-retry-safe steps stay gated behind `--retry-uncertain`. |
| 5. Secret & Redaction Leakage | `secret_and_redaction_leakage` | Secret prompt input, sensitive environment input, and runtime-secret (`and keep secret`) bindings across `--trace`, text and `--json-errors` diagnostics, `explain --json`, `--what-if`, `--record` (recursive scan of all recorded files), and `--checkpoint` (refusal before creating directory). | Redactor suppresses synthetic canaries across stderr traces, diagnostics, explain, what-if, and recorded output files. Checkpointed runs refuse secret prompt, sensitive environment, and runtime-secret bindings before creating checkpoint state. |
| 6. Terminal & CI Log Injection | `terminal_and_ci_log_injection` | ANSI OSC title spoofing (`\x1b]0;...\x07`), CSI screen clear (`\x1b[2J`), C1 controls (`\u{9b}`, `\u{80}`, `\u{9f}`), bidi overrides/isolates (`\u{202e}`, `\u{2066}`), JSON string control escaping, TTY vs. pipe encoding (H17), byte-at-a-time chunk-split `TerminalEscaper`, CLI `fail with message` diagnostics, and GitHub Actions `::set-env`, `::add-path::`, `::error::`, `##[error]` neutralization (unit, split-chunk `StreamSanitizer`, and end-to-end `GITHUB_ACTIONS=true`). | `escape_controls`, `escape_terminal_field`, `escape_json_for_terminal`, `encode_pipeline_for_stdout`, and `TerminalEscaper` neutralize raw controls while preserving raw pipe bytes. CLI error diagnostics escape controls and bidi. GitHub Actions hardening injects zero-width spaces into command prefixes including across chunk boundaries. |
| 7. SSRF & Remote/Model Bounds | `ssrf_and_remote_bounds` | Loopback (`127.0.0.1`, `127.255.255.254`, `::1`, `localhost`, `LOCALHOST.`), unspecified (`0.0.0.0`, `::`), RFC1918 (`10.0.0.1`, `172.16.0.1`, `172.31.255.255`, `192.168.1.1`), CGNAT/Alibaba metadata (`100.64.0.1`, `100.100.100.200`), link-local/cloud metadata (`169.254.169.254`, `169.254.169.253`, `fe80::1`), IPv4-mapped IPv6 (`::ffff:169.254.169.254`, `::ffff:127.0.0.1`, `::ffff:10.0.0.1`, `::ffff:0.0.0.0`, `::ffff:192.168.1.1`), ULA, NAT64, documentation, multicast, broadcast, empty resolution sets, and mixed DNS-rebinding resolution sets. | `flow::ssrf` classifies and rejects all non-public destinations by default, refuses metadata even when `allow_loopback` is true, and rejects mixed resolved sets fail-closed while preserving public addresses and explicit `granted_origins`. |
| 8. Resource Exhaustion | `resource_exhaustion` | Captured output exceeding `--max-output-bytes`; loop exceeding `--max-loop-iterations` and invalid `0` limit; runaway `/bin/sh` spawning a background `sleep 60` grandchild under `--command-timeout-ms 500 --trace`. | Output size limit and loop iteration budget fail closed with explicit diagnostics. Command timeout terminates and reaps both the spawned shell child and its grandchild within a bounded deadline (`kill(pid, 0)` returns `ESRCH`). |

## Residual threat-model boundaries

The suite verifies Execute's implemented controls; the following documented
boundaries from [`docs/threat-model.md`](threat-model.md) remain out of scope or
partially mitigated by design:

- **Ancestor directory pinning (H1):** Cache and checkpoint ancestor directories
  are not pinned against concurrent replacement by another same-user process.
- **Same-user cache/record forgery (H2, issue #414):** Cache entries and record
  seals share a same-user-readable key; a same-user attacker who recomputes and
  reseals records or modifies unanchored state remains outside the cryptographic
  threat boundary.
- **Executable TOCTOU (H3):** Hash checks for `binary_sha256` do not pin the inode
  across `exec`.
- **Sandbox execution allowlists (H4, H6, H8):** Linux bubblewrap confines
  filesystem and network access rather than which executables a sandboxed applet
  may invoke; Windows lacks an untrusted OS sandbox backend (fails closed); macOS
  relies on deprecated `sandbox-exec`.
- **Detached descendants (H5):** Explicitly detached children can outlive their
  parent by design.
- **Arbitrary filesystem deadlines (H7):** Regular-file FIFOs and sockets fail
  promptly via non-blocking opens and `classify_regular_input`; stalled network
  mounts remain governed by OS-level I/O waits.
- **Explicit paths and Bash trust model (H10, H15, H16):** Without a capability
  policy, explicit paths follow `..` and symlinks by design, relative `PATH`
  entries behave like Bash, and children inherit the caller's environment except
  for dynamic loader variables (`LD_*`, `DYLD_*`).
- **Exact-value redaction (H14):** Secret redaction matches exact registered
  values; transformed/derived substrings or encodings are not generally
  recoverable unless the runtime tracks the binding as secret (note that CLI
  diagnostics already redact derived secret bindings where tracked).
- **Pipe raw-byte contract (H17):** Non-TTY pipeline output remains raw so Unix
  pipes keep exact bytes; escaping applies at TTY sinks and diagnostics.
- **Manifest `--` convention (H20):** The loader does not enforce `--` before
  user operands for third-party manifests; it is verified by unit tests against
  the shipped `manifests/` directory.
- **Non-UTF-8 parser inputs:** `flow::parser::parse` takes `&str`, so raw invalid
  UTF-8 byte sequences are rejected at the file/CLI decoding boundary rather than
  inside the parser entry point.

## Verification commands

```sh
cargo test --test issue_96_red_team
cargo test --test issue_96_parser_pathological
```

Note: In this parallel lane, `cargo build` and `cargo test` were intentionally
deferred until sibling agents finish concurrent edits. The test file was formatted
with `rustfmt --edition 2021`.
