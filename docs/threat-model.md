# Threat model

Status: audited against implemented controls (issue #252). It states the assets,
trust boundaries, attacker models and controls, then lists the known holes with
severities. Holes marked *from SECURITY.md* are documented limitations that predate
this model. Holes marked *audit* are added only when a test under
`tests/security_*.rs`, `tests/issue_252_security_rubric.rs`, or the audit map
confirms them. Keep this file current: a change that adds a path, process, terminal,
secret or resource limit answers the vector it affects (see the
[security checklist](../CONTRIBUTING.md#security-checklist)).

The policy for disclosure and the list of supported boundaries live in
[SECURITY.md](../SECURITY.md). This document explains how those boundaries map to
attackers and tests.

## The default trust model: no policy means Bash's trust model

With no capability policy, Execute runs as the Bash-style trust model: applets,
native commands and scripts run as the caller, with the caller's file, network and
process permissions. Explicit paths keep their normal semantics, including `..` and
symbolic links, because the author asked for them. No sandbox confines them, and no
environment or argument filtering applies beyond what the program itself says.
Literal argument passing prevents implicit shell expansion, but an explicit shell
invocation still interprets shell code. Only the opt-in capability policy and OS
sandbox add the checks described in SECURITY.md; they are not on by default. A
program's `# execute-policy:` effect header is a further opt-in check, and it
applies only when the program declares it (`src/agent/policy.rs:51`).

## Assets

| Asset | Why it matters |
| --- | --- |
| User files reached by `Read`, `Save`, `UseFolder` and applets | Integrity and confidentiality of the caller's data. |
| Checkpoint journals and blobs | A tampered journal can make a resumed run repeat or skip effects. |
| Cache entries | A tampered entry can supply a stale or attacker-chosen result. |
| Records and replay inputs | They can hold inputs and outputs, so they can leak data. |
| Secret prompt answers and credentials (API keys, bearer files) | Must not reach traces, journals, records, explain or what-if output. |
| The caller's terminal | Escape sequences in untrusted text can rewrite the screen or set titles. |
| Host resources (memory, file descriptors, processes, disk) | Exhaustion stops other work on the same machine. |

## Trust boundaries

In trusted mode, trusted by design: the program author, applet manifests, the scripts and the
selected executables and their dependencies (*from SECURITY.md*: "remain trusted
inputs"). Untrusted mode adds a native-child filesystem/network boundary under
an operator-controlled policy; the interpreter, manifests and host remain trusted.

Untrusted data, by design: values that flow into a run from outside the script:

- applet and command output, and streamed output;
- environment variables and program input values;
- file contents and file names inside directories the program reads;
- remote model and HTTP responses;
- request bodies and documents sent to the live control endpoint.

Other users of the machine: refused. Live control checks the peer's user identity
before it accepts data. Other processes of the same user are not isolated from the
caller's state, see the holes below.

## Attacker models

- **A1, hostile data source.** Crafts output, input values, environment values or file
  names that try to escape a directory, inject an argument or command, inject terminal
  escapes, or inflate output.
- **A2, hostile remote endpoint.** Returns crafted model or HTTP responses, or tries to
  redirect a request.
- **A3, racing same-user process.** Swaps a path component for a symbolic link between a
  check and an open, or replaces an executable between a hash and a launch.
- **A4, tampering with state.** Edits cache, checkpoint or record files that the same
  user owns.
- **A5, resource exhaustion.** Supplies huge inputs, deep nesting, endless output or
  blocking files (FIFOs, devices) to stall the run or the host.

A1 and A5 are in scope for the adversarial suite. A3 and A4 are partly in scope: the
cache and checkpoint code rejects symbolic links and unsafe permissions, but races on
ancestor directories remain open (below).

## Controls and where they are tested

| Vector | Controls | Evidence |
| --- | --- | --- |
| Traversal and symbolic links (cache, checkpoint, schedule, program discovery) | Cache reads require regular files; no-follow opens; owner and mode checks; checkpoint no-follow, private permissions, and pinned directory descriptors. Schedule state (`src/schedule.rs`, `ScheduleState::save_atomic` / `load` / `load_optional`) uses `refuse_if_symlink`, `write_sibling_temp_private` (`create_new(true)`, mode `0o600` on Unix, `O_NOFOLLOW | O_CLOEXEC`), `sync_all`, atomic rename, directory `sync_all`, `read_regular_no_follow` (`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, regular-file re-check, size cap), and constant-time SHA-256 verification. Program directory discovery (`src/program_files.rs`, `walk_program_directories`) refuses dangling/unreadable symlinks and symlinks whose canonical target escapes the discovery root (`ProgramWalkError`), tracks canonical directory identities to break symlink cycles, and enforces depth/entry/file/byte bounds; `scan_program_directory` refuses symlinked roots and skips symlink entries. *From SECURITY.md and issues #492/#539.* | `tests/cache_security.rs`, `tests/checkpoint_*.rs`, `tests/issue_252_security_rubric.rs` |
| Traversal and symbolic links (explicit paths) | None by design: explicit paths keep normal semantics. A policy adds path checks. | Policy tests in `tests/capability_policy.rs`. |
| Check-then-open | Opened file descriptor is checked again on Unix cache reads, schedule reads (`read_regular_no_follow`), and model fixture/env-file opens (`open_regular_no_follow`, `security::open_private_file`). Ancestor directory swaps above unpinned paths remain open (H1). | `tests/cache_security.rs`, `tests/issue_252_security_rubric.rs` |
| Argument, environment, and systemd unit-name flag injection | Literal argv-only execution for ordinary commands prevents implicit shell expansion; policy environment allowlist clears inherited variables; explicit shells run only on request. Transient systemd user-scope helpers (`src/runtime/handoff.rs`) validate unit names via `validate_unit_name` (rejecting empty stems, leading `-` flag injection, non-`[A-Za-z0-9:_-]` bytes, and lengths over `MAX_UNIT_NAME_LEN`), slices (`validate_slice_name`), glob patterns (`validate_unit_pattern`), allow-listed unit properties (`ALLOWED_UNIT_PROPERTIES`, excluding `User`, `Group`, `ExecStart*`, `RootDirectory`, and `AmbientCapabilities`), env keys/values, and working directories, reject NUL/CR/LF controls and empty command argv (`validate_command_argv`), and emit `--` before child arguments in `app_launch_argv`, `uwsm_app_argv`, and `systemd_run_scope_args` (issue #353 wiring still pending for `systemd_run_scope_args`). | `tests/direct_commands.rs`, `tests/capability_policy.rs`, unit tests in `src/runtime/handoff.rs` |
| Terminal escapes | Errors and diagnostics escape terminal controls and bidi-format characters while preserving message layout (`src/main.rs:270`, `src/terminal_text.rs:9`). The `fail with message` text is escaped before it is stored as the exit message (`src/runtime.rs:470`, unit test `program_exit_tests::fail_messages_escape_terminal_controls`). Generated help, prompt questions, and text explain additionally escape LF/TAB and Unicode line separators inside program-derived fields while preserving intentional template and row separators (`terminal_text::escape_controls`, `escape_terminal_field`, `escape_json_for_terminal`). Command environment names reject control characters. Pipeline output stays raw into pipes so pipes keep their bytes (H17); terminal sinks get captured, escaped text (`encode_pipeline_for_stdout`) so model output cannot rewrite the screen. | Unit tests in `src/terminal_text.rs`, `src/agent/help.rs`, `src/prompt.rs`, and `src/parser.rs`; explain regressions in `tests/agent_explain_json.rs`; `tests/issue_252_security_rubric.rs` |
| Secrets in traces, journals, records, explain and what-if | Secret prompts are read with echo off. Environment input values are sensitive by default and redacted from `--record`; values are withheld from inspect, live reads and snapshots. `from public environment` explicitly opts a value out of this handling. `env.load` can mark all or selected loaded values secret for redaction and Secret-label handling. Checkpointed runs refuse secret prompt/sensitive environment inputs and runtime-secret bindings before effects (programs: `src/runtime/resume.rs:774`, and secret prompts at `src/main.rs:1905`; graphs: `src/main.rs:1282`; runtime secret bindings: `tests/runtime_secret_checkpoint.rs`). The live paused debugger view withholds sensitive bindings via `withhold_secret_bindings` (`src/live/debug.rs`, `src/live/state.rs`); they do not store a secret answer as an HMAC. Model failures emit static failure classes only (`models::diagnostic`), and sensitive HTTP headers are replaced with `[REDACTED]` (`capabilities::redact_http_headers`) and promoted to `secret` sensitivity. Checkpoint input digests for supported inputs use a keyed HMAC. Redaction is by exact value (H14). | `tests/security_redaction.rs`, `tests/prompt_inputs.rs`, `tests/env_load.rs`, `tests/what_if_confirm.rs`, `tests/issue_252_security_rubric.rs` |
| Checkpoint state tampering and guessing | Journals (versions 1–6 in `src/runtime/checkpoint.rs`) are checksummed and chained; input digests are an HMAC under a per-user key (`keyed_inputs`, H11) with lineage digests excluding unkeyed legacy signatures; element and graph logs are anchored in the journal, and a shorter or re-chained log refuses the resume. | `src/runtime/checkpoint.rs` unit tests, `tests/checkpoint_*.rs`, `tests/crash_consistency.rs` |
| Working directory | `use folder` and `cd` open the folder, authorize the resolved path, check identity and record the resolved path; children enter the opened directory (H12). | `tests/security_fixes.rs` (Unix) |
| Daemon socket | A private per-user socket directory, owner checks on the socket and the directory, a peer user-id check after connect, and refusal of a second daemon. Forwarded runs inherit the client's directory, environment, umask and limits. | `tests/daemon_cli.rs` (Unix) |
| Parsers and decoders fed hostile bytes | Sixteen libFuzzer targets (`fuzz/Cargo.toml`, sources in `fuzz/fuzz_targets/`; the `matrix` in `.github/workflows/fuzz.yml` names the same sixteen), a replay of seeds and saved crashes on every push, and property tests that journals mutate into typed errors. | [`fuzz.yml`](../.github/workflows/fuzz.yml), `tests/fuzz_regressions.rs`, `tests/crash_properties.rs` |
| Live control | Peer identity check; two-second wire budgets; explicit grants; same-user plane. | `benchmarks/security-2026-10-15-live-transport.json` |
| Model transport and local-model SSRF/loopback guard (#376) | `validate_endpoint` (`src/models.rs`) allows HTTPS, with HTTP only for loopback (`127.0.0.0/8`, `::1`, `localhost` case-insensitive), and rejects userinfo (including bare `@`), query, fragment, and missing hosts. `post_json` disables redirects (`max_redirects(0)`) and proxies (`proxy(None)`). Local Jev backends (`resolve_local_backend` in `src/models.rs`) refuse non-loopback endpoints unless `EXECUTE_MODEL_GRANTED_ORIGIN` explicitly grants that exact canonical origin. Live loopback endpoints additionally require `EXECUTE_MODEL_ALLOW_LOOPBACK` (`model_loopback_allowed`); hermetic `--fixture`/`--fixture-dir` runs never open sockets and are exempt. The two-layer SSRF guard (`check_endpoint_ssrf` before resolution and `SsrfSystemResolver` at connect time, delegating to `src/ssrf.rs`) refuses private, loopback, CGNAT, link-local/metadata, ULA, multicast, and IPv4-mapped IPv6 forms unless explicitly granted. Default provider keys attach only to exact default HTTPS hosts (`select_credential`, `is_default_host`); custom endpoints receive keys only via explicit `EXECUTE_MODEL_KEY_*` `--api-key-env`, and `env_file` uses `security::open_private_file`. The remote client uses the same resolver check at connect time (`src/remote.rs`). | `tests/models.rs`, `tests/ssrf_guard.rs`, `tests/issue_252_security_rubric.rs` |
| Default model sink and data-flow policy (#375) | See [`security-dataflow.md`](security-dataflow.md). With an active data-flow policy, a model call that names no `endpoint` is checked against the default provider endpoint before any socket opens (`authorize_default_model_sink` in `src/capabilities.rs`); hermetic runs with a `fixture` are exempt. `ModelSinkClass` separates `fixture`, `local` (loopback-only), and `remote` sinks; `remote` sinks never inherit `local.allow`. In-process HTTP authorization (`authorize_http_origin` / `authorize_http_origin_with_headers`) enforces origin allowlists, by-name SSRF checks, sensitive-header redaction, and `secret` sensitivity promotion. Persistence gates (`cache`, `checkpoint`, `save`) deny `secret` plaintext unconditionally and `unknown` when a policy is active; cache-purity checks and `secrets.environment` are documented in [`security-dataflow.md`](security-dataflow.md) (along with pending CLI/explain/dispatch wiring notes). | `tests/security_dataflow_runtime.rs`, `tests/issue_375_model_dataflow.rs`, `tests/issue_252_security_rubric.rs` |
| Untrusted execution mode and effect header (opt-in, #369) | Capability policies default native children to `ExecutionMode::Untrusted` (`src/capabilities.rs`, `execution_mode`), requiring an OS sandbox regardless of `sandbox_required` and refusing execution without a policy (`require_execution_policy`, `SandboxRefused`). `validate_native_enforcement` refuses native `network_origins` restrictions and unknown native effects. `annotate_enforcement` marks static plan steps `os_sandbox_required`, `refused`, `declared_only`, or `host_managed`. Separately, a leading `# execute-policy: allow ...` header makes `run` and `resume` refuse a finite program whose static plan has effects outside the declared categories, before any input is read or effect runs (`src/agent/policy.rs`, `enforce_header` / `header_categories`). A program without a header keeps the legacy path; graphs with headers are refused. The check needs the `agent-advisory` feature (on by default in `Cargo.toml`); a build without it refuses a header-bearing program. | `tests/lane_v8_untrusted.rs`, `tests/lane_x2_policy_header.rs`, `tests/agent_instance_policy.rs`, `tests/agent_explain_json.rs`, `tests/issue_252_security_rubric.rs` |
| Manifest loading and integrity | A manifest directory is verified once, with its ancestors, and each manifest file is checked against its own metadata (`src/manifest.rs:1290`, `src/security.rs:1791`). The default directory must match the bundled file set (`src/manifest.rs:1561`). Each shipped file is compared by SHA-256 against the bundled index (`src/manifest.rs:1021`): under `ManifestCheck::Full` at load (`src/manifest.rs:1581`), and under `ManifestCheck::Lazy` when a manifest is first used (`src/manifest.rs:1069`), so a same-size edit is refused. Operands are not given a `--` by the loader: `build_arguments` concatenates the manifest's arguments as written (`src/manifest.rs:2655`). | `tests/manifest_trust.rs`, unit test `manifest::tests::same_size_manifest_edit_is_detected_by_content_hash` |
| Resource limits | Output limits, record size limits, command timeouts, parser nesting depth, live budgets, schedule state size cap (`MAX_SCHEDULE_STATE_BYTES`), discovery depth/entry/file/byte bounds (`ProgramWalkLimits`), and per-child `resource_limits` rlimits under capability policies (`src/capabilities.rs`). | `tests/cache_security.rs`, `tests/conditions.rs`, `tests/adversarial.rs`, `tests/issue_252_security_rubric.rs` |
| Policy (opt-in) | Strict policy schema; per-applet grants; environment cleared and allowlisted; `host_environment` allows selected `accept ... from environment` inputs and defaults empty; path grants checked before effects; OS sandbox when required. `deny_privileged` treats interpreter/text-processor wrappers (including versioned executable names) as requiring `allow_wrappers`; the explain/effects gate marks launchers as privileged. | `tests/capability_policy.rs`, `tests/security_dataflow_runtime.rs`, `tests/issue_252_security_rubric.rs` |
| Review, record and replay | Review fingerprints cover module source and packages. `--record` registers secret and sensitive environment input values with the redactor before the plan is written (`src/security.rs:766`, called from `src/main.rs:2309`), and the what-if fingerprint covers manifest-declared module sources, package manifests, locks and transitive package sources (`src/agent/what_if.rs:63-172`). `--record` redacts secret and sensitive environment inputs and persists the policy-decision audit as a hash-chained log with its lifetime total, each configured policy named by version and a one-way content digest, a v2 audit seal (`audit_mac`) binding `record_id`, program/plan hashes, and policy context, and a whole-record seal (`record_mac`) over `run.json`, `program.program`, `trace.jsonl`, and kept blobs under the per-user key. `show-run` is warn-open, always presenting the record and labeling anything short of fully verified seals as unsealed, legacy, or untrusted. The chain and seals are unanchored (same file, same-user-readable key), so a same-user forger who recomputes and reseals them still verifies (issue #414). Replay refuses detached launches and handovers. | `src/agent/what_if.rs`, `src/record.rs`, `tests/security_redaction.rs` |
| `unsafe` soundness audit | Every `unsafe` block and `unsafe impl` across `src`, `tests`, `browser`, `fuzz`, `examples`, and `benches` requires a `// SAFETY:` comment, verified cross-platform by `tools/check_unsafe.py` (categorizing POSIX FFI, Win32 FFI, macOS FFI, and test-only sites) and enforced by Cargo lints (`unsafe_op_in_unsafe_fn = "deny"` and `undocumented_unsafe_blocks = "deny"` in `Cargo.toml`). | `tools/check_unsafe.py`, `Cargo.toml` |

## Known holes

### Native confinement and panic boundaries (issues #369 and #368)

Capability policies now default command and persistent-worker launches to
untrusted mode. The native command builder requires the existing platform
sandbox and refuses setup failures, unsupported native effects, and
origin-specific native grants. Explicit `--execution-mode trusted` retains
the declaration-only trust model unless an individual grant requires a
sandbox. Untrusted execution needs a policy; there is no implicit ambient
filesystem grant. System runtime reads remain part of the sandbox profile.
The platform/mode guarantee table is in [SECURITY.md](../SECURITY.md).

Windows native execution is refused in untrusted mode. Job-object lifetime
management is not an access-control sandbox. Linux uses bubblewrap, not
Landlock/seccomp; macOS uses the existing deprecated sandbox-exec facility.
These mechanisms do not isolate the interpreter itself or protect against
kernel vulnerabilities, unlimited resource use, executable replacement races,
or unrelated same-user processes. Native origins cannot be filtered by these
backends: exact-origin access belongs to host-managed remote applets.

Release panics terminate the containing process. Long-lived CLI hosts install
a single structured stderr diagnostic, with payload withheld and unknown
step/line represented as null. Daemon-forwarded runs have a process boundary;
graph/task workers and listener handlers share their host's fate. Use an
external supervisor; generated systemd services use Restart=on-failure.
Checkpoint commits survive process termination, while an unfinished effect
retains the ordinary uncertain-outcome retry gate. Standalone finite task
hook installation and worker-local source context remain integration work in
the task runtime. See the per-host table in SECURITY.md.

Unix CI must execute the bubblewrap/macOS denial tests with a working sandbox
(a skipped availability probe is not acceptance), verify writes outside grants
and network connections without a grant are denied, and run failpoint panic
tests with an abort-built binary. It must also verify daemon-parent survival,
generated-service restart after an abort, and checkpoint resume. Cross-target
compilation on Windows cannot establish any of these runtime properties.
The panic command is `cargo test --offline --release --features full,failpoints
--test lane_v8_panic`; Linux must run both the checkpoint and forwarded-daemon
tests rather than merely compiling their Unix-only bodies. Run Linux/macOS
`platform::sandbox::tests` with a usable sandbox, including the Linux
`executable_mount_is_read_only_without_a_write_grant` regression. Run
`lane_v8_untrusted` and `lane_v8_hosts` on each native CI platform. The generated
service test checks restart configuration; CI with a real systemd/launchd
manager must additionally observe an injected abort followed by a restarted
host, without retrying an uncertain external effect silently.

Severity scale: **High** breaks a documented guarantee for a supported configuration.
**Medium** breaks a guarantee under a realistic same-user or policy-enabled attack.
**Low** is a documented limit with a small blast radius, or a fail-closed gap.
**Informational** is a design boundary that users must understand.

| ID | Hole | Severity | Source |
| --- | --- | --- | --- |
| H1 | Ancestor directories of cache and checkpoint paths are not pinned against concurrent replacement. | Medium | *From SECURITY.md* |
| H2 | Cache entries are not authenticated against another process of the same user; there is no integrity envelope. | Medium | *From SECURITY.md* |
| H3 | Executable hash checks do not pin the inode through `exec`; a replacement can happen between hashing and launch. | Medium (policy with `binary_sha256`) | *From SECURITY.md* |
| H4 | Linux bubblewrap limits filesystem and network access but not which executables the sandboxed applet can start. | Medium (policy with `sandbox_required`) | *From SECURITY.md* |
| H5 | Detached descendants can outlive their parent; no universal cleanup guarantee. | Low | *From SECURITY.md* |
| H6 | Windows does not support required applet sandboxes. Policies that require them fail closed. | Low (fail-closed availability gap) | *From SECURITY.md* |
| H7 | Arbitrary filesystem operations have no deadlines; a FIFO or a stalled network mount can block a run. | Medium (resource exhaustion) | *From SECURITY.md* |
| H8 | The macOS sandbox uses the deprecated, undocumented `sandbox-exec` interface. | Low | *From SECURITY.md* |
| H9 | Live control is a same-user plane that grants native execution as that user. | Informational | *From SECURITY.md* |
| H10 | Explicit paths follow symbolic links and `..` by design under Bash's trust model. | Informational | *From SECURITY.md* |
| H11 | Checkpoint input digests were unkeyed SHA-256, so low-entropy inputs could be guessed from a journal. **Fixed:** new checkpoints record an HMAC under the per-user key. Journals written before the switch match the legacy digest once, and the resume rewrites them with the keyed digest. A marked journal never matches the legacy digest. Journals from before the switch also lack the keyed marker, so the rule is version-gated by that marker. A newer build's journals are refused by older builds. | Medium, fixed | *audit* |
| H12 | The working directory set by `use folder` (and `cd`) was re-resolved by path. **Narrowed:** the folder is opened first and the path it resolves to is authorized. The handle then records that resolved path, so later relative paths join onto the authorized directory. Call frames carry a duplicate of the handle, and background jobs and handoffs use the run's handle, so a link swapped later cannot move them. Launched children enter the opened directory with `fchdir` before `exec`. Still path-based: sandboxed children (the sandbox sets its own directory), and the runtime's own relative file operations, which are checked on their resolved targets when they open. Test: `a_relative_read_after_a_swapped_link_reads_the_authorized_directory` (Unix, `tests/security_fixes.rs`). | Low, narrowed from Medium | *audit* |
| H13 | Read and use-folder identity checks use device and inode on Unix only. Windows has no equivalent check. | Low | *audit* |
| H14 | Redaction matches exact secret values only; a derived value (a substring, an encoding, a case change) is not redacted. | Low | *audit* |
| H15 | Relative `PATH` entries resolve against the working directory, as in Bash. A program that chooses both the directory and `PATH` from data can run an executable from that directory. | Low, Bash-model | *audit* |
| H16 | With no policy, a child inherits the caller's full environment, except that the dynamic loader's variables (`LD_*`, `DYLD_*`) cannot be set from a program or manifest. | Informational, Bash-model | *audit* |
| H17 | Applet stdout is passed through raw so Unix pipes keep their bytes. Terminal control bytes in error text and diagnostics are escaped; pipeline output to a terminal is captured and escaped instead (`terminal_text::encode_pipeline_for_stdout`, gated on `stdout_is_terminal`), so model text cannot rewrite the screen while pipes keep exact bytes. | Informational | *audit* |
| H18 | Listeners and persistent workers launch with a path-based working directory, not a handle. A link swapped in after a `use folder` that set their directory can move them. Background jobs and handoffs already carry the run's handle. | Low, follow-up | *audit* |
| H19 | The daemon reads each request on its single accepting thread (it must stay single-threaded because it forks), with one total 2 second deadline for the request read. A same-user client that connects and sends nothing delays other clients for up to 2 seconds. Other users cannot connect. | Low, same-user delay | *Documented in `src/agent/daemon.rs`* |
| H20 | The `--` end-of-options rule is a manifest-authoring convention. The loader does not insert or require `--` before user operands (`build_arguments`, `src/manifest.rs:2655`). The only check is the unit test `option_like_manifest_operands_follow_a_double_dash` (`src/manifest.rs`), which scans the shipped `manifests/` directory. A third-party manifest with an operand after an option, and no `--`, is not refused at load. | Low, manifest-trusted | Verified in the code |

Fixed in the audit, with the test that shows each fix:

- Error text reaching stderr escapes control bytes (`terminal_text::escape_controls`, unit test).
- `and environment` refuses `LD_*` and `DYLD_*` without a policy (`tests/security_fixes.rs`).
- A one-of input error does not echo a sensitive value (`tests/security_fixes.rs`).
- `Read` and `use folder` authorize the resolved path and check identity against the opened file (`tests/security_fixes.rs`, Unix links module).
- Record blob names must be the writer's `blobs/<sha256>` form, and record files are read without following links (unit tests in `src/record.rs`).
- A journal written before the keyed digest matches its legacy digest once and is rewritten with the keyed digest; a keyed journal never matches the legacy digest (unit tests `a_legacy_journal_matches_its_unkeyed_digest_once_and_migrates_to_the_keyed_form` and `a_legacy_digest_is_refused_for_a_keyed_journal_and_for_changed_inputs` in `src/runtime/checkpoint.rs`, Unix-only).
- A secret prompt on Windows refuses to run if echo cannot be turned off.
- `ensure` rechecks the link type just before it renames a replacement link (narrow window remains).
- `fs.transaction.recover` restricts a journal directory's Windows ACL only after the journal has been read and validated (`src/applets/transaction.rs:480-505`). The ACL behavior is Windows-only and no test in this pass asserts it.
- A same-size edit to a shipped default manifest is refused by content hash (`src/manifest.rs:1021`, unit test `same_size_manifest_edit_is_detected_by_content_hash`).

The checks in `tests/security_fixes.rs` marked Unix run on Linux and macOS in CI.

## Continuous security checks

Scheduled and per-push workflows exercise these controls; see
[CONTRIBUTING](../CONTRIBUTING.md#continuous-integration-and-nightly-checks) for the full list.

- [`security.yml`](../.github/workflows/security.yml): `cargo audit` and `cargo deny`
  (licenses, sources, duplicate versions), a gitleaks scan of the history, a refusal of
  tracked env files, CodeQL for Rust (advisory until a run confirms it) and dependency
  review on pull requests.
- [`fuzz.yml`](../.github/workflows/fuzz.yml): seed and crash replay on every push; the
  sixteen fuzz targets for 20 minutes each, nightly (`fuzz.yml` schedule `23 2 * * *`).
- [`sanitizers.yml`](../.github/workflows/sanitizers.yml): nightly Miri on the pure
  modules, AddressSanitizer and ThreadSanitizer on the library unit tests.
- `tools/check_unsafe.py` in the native checks: every `unsafe` block and impl has a
  `// SAFETY:` comment across all `cfg` targets (supporting `--list`, `--summary`,
  and `--audit-json`), complementing `Cargo.toml`'s `[lints.rust]
  unsafe_op_in_unsafe_fn = "deny"` and `[lints.clippy] undocumented_unsafe_blocks =
  "deny"`.
- [`crash-consistency.yml`](../.github/workflows/crash-consistency.yml) and
  [`soak.yml`](../.github/workflows/soak.yml): nightly kill and write-failure runs of
  checkpoints, and one-hour resource soaks.
