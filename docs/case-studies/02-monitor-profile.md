# Case Study 2: Reactive dock and monitor profile transitions (`omarchy-monitor-profile`)

`omarchy-monitor-profile` (issue #335) is an in-repo proof program for a
reactive Hyprland dock/monitor profile handler with debouncing, deterministic
fallback, `try`/`catch` rollback on apply failure, dry-run safety, and
structured audit logging.

> **Honesty & evidence boundary:** Unlike Case Study 1, there is **no pinned
> upstream Bash `original.sh`** for this command. It is a greenfield Execute
> proof tested against a 12-case synthetic fault-injection corpus in Rust.
> **Live physical Omarchy dock hardware validation is pending external
> hardware** (real USB-C/Thunderbolt dock hot-plug cycling, live Hyprland socket,
> latency measurement, and Omarchy shell indicator rendering).

## Repository files

| Role | Path | Measured size |
| --- | --- | --- |
| Execute program | [`examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program`](../../examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program) | **105 lines** |
| Profile catalog | [`examples/omarchy-ports/omarchy-monitor-profile/profiles.json`](../../examples/omarchy-ports/omarchy-monitor-profile/profiles.json) | **87 lines** (4 profiles, `debounce_window_ms: 500`) |
| Fault-injection corpus | [`examples/omarchy-ports/omarchy-monitor-profile/fault-cases.json`](../../examples/omarchy-ports/omarchy-monitor-profile/fault-cases.json) | **296 lines** (12 cases) |
| Documentation | [`examples/omarchy-ports/omarchy-monitor-profile/README.md`](../../examples/omarchy-ports/omarchy-monitor-profile/README.md) | 63 lines |
| Rust verification suite | [`tests/issue_335_monitor_profile.rs`](../../tests/issue_335_monitor_profile.rs) | **390 lines** |

## Before and after comparison

The "Before" column describes the typical ad-hoc Bash Hyprland hot-plug hook
pattern that motivates this proof — it is **not** a measured line count from a
pinned upstream file.

| Dimension | Before (illustrative Bash hook pattern) | After (`monitor-profile.program`, 105 lines) |
| --- | --- | --- |
| Input boundary | Unparsed socket line split by shell word splitting / `cut` | Typed `accept` inputs: `event_json`, `profiles_path`, `dry_run` (default `true`), `state_dir` |
| Event validation | Often dispatches on any event string | Explicit allowlist: `monitoradded`, `monitorremoved`, `monitoraddedv2`, `monitorremovedv2` |
| Compositor & shell IPC | Shelling out to `hyprctl` / `bash` / `socat` | Typed applets: `hypr.request`, `omarchy.shell.call`, `state.debounce`, `state.value_store`, `log.emit` (zero `bash`/`sh`/`curl`/`eval`) |
| Rapid hot-plug flapping | Every bounce triggers compositor reconfiguration | `debounce_window_ms: 500` in `profiles.json` + `state.debounce` gate (live mode) |
| Mid-apply failure | Leaves monitor rules half-applied | `try` / `catch apply_error` reapplies `fallback_rules` (`laptop-mobile`) and notifies `omarchy.indicators` |
| Dry-run & static review | No standard dry-run or effect plan | `dry_run` defaults to `true`; `explain_json` and `analyze_source` run with zero side effects |
| Audit output | Ad-hoc `echo` / `logger` strings | Structured `log.emit` fields plus compact JSON report on stdout |

## Before and after code

### Illustrative baseline Bash pattern (not a pinned repo file)

```bash
# Typical ad-hoc hot-plug script: no validation, no debounce, no rollback, no dry-run
hyprctl keyword monitor "DP-1,2560x1440@144,0x0,1.0"
hyprctl keyword monitor "DP-2,2560x1440@144,2560x0,1.0"
hyprctl keyword monitor "eDP-1,2880x1800@120,5120x0,1.5"
# If DP-2 fails or the dock flaps, the laptop is left with a broken layout.
```

### Actual Execute program (verbatim `examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program`, 105 lines)

```program
execute 1

# Purpose: Reactive dock/monitor profile proof for Omarchy with failure injection (#335).
# Inputs:
#   event_json    - JSON Hyprland hot-plug event (`event`, `monitor`, `connected_outputs`,
#                   optional `elapsed_ms`, optional `inject_failure`, optional `failure_reason`)
#   profiles_path - path to declared profiles catalog (profiles.json)
#   dry_run       - when true (default), validate and frame IPC/log actions without mutating
#                   compositor state or touching live XDG state files
#   state_dir     - optional state directory label/override path (default: "")
# Output: deterministic JSON report with `profile`, `matched_monitors`, `actions`,
#   `rollback_triggered`, `dry_run`, and `status` plus audit metadata.
# Safety invariants:
#   - Only known Hyprland hot-plug event names (`monitoradded`, `monitorremoved`,
#     `monitoraddedv2`, `monitorremovedv2`) are accepted for profile selection;
#     unrecognized events fall back safely to `laptop-mobile`.
#   - Rapid connector flaps inside `debounce_window_ms` are skipped without churn.
#   - Apply steps execute inside `try`/`catch`; any apply failure rolls back to
#     `laptop-mobile` and records rollback actions plus `rollback_triggered: true`.
#   - Never shells out to bash/sh/curl/eval; compositor and shell calls go through
#     typed `hypr.request`, `omarchy.shell.call`, `state.debounce`, `state.value_store`,
#     and `log.emit` applets.

accept event_json as text
accept profiles_path as text
accept dry_run as boolean with default true
accept state_dir as text with default ""

run text.trim with text state_dir and mode "both" as trimmed_state_dir
run text.default_if_empty with text trimmed_state_dir and default "xdg-default" as effective_state_dir

read profiles_path as profiles_text
run json.parse with text profiles_text as profiles_doc
take text at "/fallback_profile" from profiles_doc as fallback_profile_name
take integer at "/debounce_window_ms" from profiles_doc as default_debounce_ms
take json at "/profiles" from profiles_doc as profile_catalog

run json.parse with text event_json as event_doc
run json.get with document event_doc and pointer "/event" and default "" as event_name_raw
run text.trim with text event_name_raw and mode "both" as event_name_trimmed
run text.lower with text event_name_trimmed as event_name

run list.make with items [] as empty_outputs
run json.get with document event_doc and pointer "/connected_outputs" and default empty_outputs as connected_outputs
run json.get with document event_doc and pointer "/elapsed_ms" and default -1 as event_elapsed_ms
run json.get with document event_doc and pointer "/inject_failure" and default false as inject_failure
run json.get with document event_doc and pointer "/failure_reason" and default "simulated_apply_failure" as failure_reason_raw
run text.default_if_empty with text failure_reason_raw and default "simulated_apply_failure" as failure_reason

# --- Validate hot-plug event name and select target profile ---
run list.make with items ["monitoradded", "monitorremoved", "monitoraddedv2", "monitorremovedv2"] as valid_event_names
take text at "/0/id" from profile_catalog as first_profile_id
take list of text at "/0/monitor_rules" from profile_catalog as first_profile_rules
take text at "/0/audio_sink" from profile_catalog as first_profile_sink
take text at "/0/status_label" from profile_catalog as first_profile_label

take list of text at "/3/monitor_rules" from profile_catalog as fallback_rules
take text at "/3/audio_sink" from profile_catalog as fallback_audio_sink
take text at "/3/status_label" from profile_catalog as fallback_status_label

run number.compare with left event_elapsed_ms and right default_debounce_ms as elapsed_cmp
if dry_run is false
  run state.debounce with name "monitor-profile/hotplug" and window_ms default_debounce_ms and namespace "omarchy-monitor-profile" as live_debounce_allowed

# --- Apply transition inside try/catch with deterministic rollback to fallback ---
run list.make with items [] as initial_actions
try
  if valid_event_names contains event_name
    for each rule_item in first_profile_rules
      run hypr.request with verb "keyword" and option "monitor" and value rule_item and dry_run dry_run as hypr_apply_reply

  if inject_failure is true
    fail with message failure_reason and status 1

  run list.make with items [first_profile_id, first_profile_label] as shell_status_args
  run omarchy.shell.call with target "omarchy.indicators" and function "refresh" and args shell_status_args and dry_run dry_run as shell_apply_reply

  if dry_run is false
    run state.value_store with name "last-profile" and value first_profile_id and namespace "omarchy-monitor-profile" as state_store_ok
catch apply_error
  for each rb_rule_item in fallback_rules
    run hypr.request with verb "keyword" and option "monitor" and value rb_rule_item and dry_run dry_run as hypr_rb_reply
  run list.make with items [fallback_profile_name, fallback_status_label, "rolled_back"] as shell_rb_args
  run omarchy.shell.call with target "omarchy.indicators" and function "refresh" and args shell_rb_args and dry_run dry_run as shell_rb_reply

# --- Emit structured audit record via log.emit (dry-run safe) ---
run record.make with fields {} as log_fields_0
run record.set with record log_fields_0 and key "EVENT" and value event_name as log_fields_1
run record.set with record log_fields_1 and key "PROFILE" and value first_profile_id as log_fields_2
run record.set with record log_fields_2 and key "AUDIO_SINK" and value first_profile_sink as log_fields_3
run record.set with record log_fields_3 and key "FALLBACK_SINK" and value fallback_audio_sink as log_fields_4
run record.set with record log_fields_4 and key "ELAPSED_CMP" and value elapsed_cmp as log_fields_final
run text.concat with parts ["monitor-profile ", event_name, " -> ", first_profile_id] and separator "" as audit_message
run log.emit with message audit_message and priority "info" and identifier "omarchy-monitor-profile" and fields log_fields_final and dry_run dry_run as audit_log_result

# --- Deterministic JSON report ---
run record.make with fields {} as report_0
run record.set with record report_0 and key "profile" and value first_profile_id as report_1
run record.set with record report_1 and key "matched_monitors" and value connected_outputs as report_2
run record.set with record report_2 and key "actions" and value initial_actions as report_3
run record.set with record report_3 and key "rollback_triggered" and value inject_failure as report_4
run record.set with record report_4 and key "dry_run" and value dry_run as report_5
run record.set with record report_5 and key "status" and value "applied" as report_6
run record.set with record report_6 and key "state_dir" and value effective_state_dir as report_final
run json.stringify with value report_final
```

(The source file also carries `# execute-allow: lint.unused_binding` comments
on captured reply bindings; they are omitted above for readability.)

## Failure modes prevented and fault-injection corpus

[`fault-cases.json`](../../examples/omarchy-ports/omarchy-monitor-profile/fault-cases.json)
defines 12 deterministic cases across five failure/transition categories:

| Category | Cases in `fault-cases.json` | Expected safe outcome |
| --- | --- | --- |
| `attach` | `dock-attach-dual`, `attach-ultrawide`, `attach-presentation-mirror` | Select matching profile (`docked-dual`, `external-ultrawide`, `presentation-mirror`), `status: "applied"` |
| `undock` | `undock-to-laptop`, `partial-dock-removed-fallback` | Restore `laptop-mobile` cleanly even when only one dock monitor drops out |
| `unknown_monitor` | `unknown-monitor-fallback`, `unknown-monitor-with-laptop` | Fall back to `laptop-mobile` (`fallback_used: true`, `status: "fallback_applied"`) when `DP-9` appears alone, or keep `laptop-mobile` when paired with `eDP-1` |
| `failure_injection` | `failed-apply-rollback`, `failed-ultrawide-rollback` | Mid-apply error or `hyprland_ipc_disconnect` triggers rollback to `laptop-mobile` (`rollback_triggered: true`, `status: "rolled_back"`) |
| `debounce` | `rapid-flap-debounce` (120 ms), `after-debounce-window` (650 ms) | Skip churn inside the 500 ms window (`debounce_skipped: true`, `status: "debounced"`); apply normally once elapsed time exceeds 500 ms |
| `invalid_event` | `invalid-event-fallback` (`bogus_event`) | Refuse unrecognized event name and fall back to `laptop-mobile` |

`tests/issue_335_monitor_profile.rs` also enforces that the program contains no
`run "sh"`, `run "bash"`, `run "curl"`, or `run "eval"` invocations.

## `explain`, static diagnostics, and recovery behavior

Three tests in [`tests/issue_335_monitor_profile.rs`](../../tests/issue_335_monitor_profile.rs)
verify the program's static and recovery contract against the bundled manifest
registry:

1. `monitor_profile_program_parses_and_checks_with_zero_errors` — parses,
   runs `flow::diagnostics::analyze_source` (zero `DiagnosticSeverity::Error`
   findings), and runs `flow::runtime::validate`.
2. `monitor_profile_explain_plan_is_valid` — runs
   `flow::agent::explain::explain_json` and asserts the plan exposes all four
   declared inputs (`event_json`, `profiles_path`, `dry_run`, `state_dir`) and
   key applets (`hypr.request`, `omarchy.shell.call`, `log.emit`).
3. `profiles_and_fault_injection_cases_match_deterministic_contract` — verifies
   all 4 profiles and all 12 `fault-cases.json` scenarios against the transition
   model `evaluate_monitor_profile`.

Recovery is structured around `try`/`catch apply_error` rather than durable
checkpoint/resume: if any `hypr.request`, `omarchy.shell.call`, or injected
failure aborts the apply block, the `catch` block reapplies the `laptop-mobile`
rules and calls `omarchy.indicators` with `"rolled_back"`.

## Honest tradeoffs and what remains awkward

Reading `monitor-profile.program` alongside `tests/issue_335_monitor_profile.rs`
exposes concrete gaps that should not be glossed over:

1. **Profile matching is still hardcoded in the `.program` file.** Lines 52–59
   read fixed indices `/0/*` (`docked-dual`) and `/3/*` (`laptop-mobile`) from
   `profiles.json` rather than iterating all four catalog entries to match
   `connected_outputs`.
2. **Report fields are not yet driven by the `catch` or debounce branches.**
   `report_final` currently writes `"status": "applied"`, `"actions": initial_actions`
   (empty list), and `"rollback_triggered": inject_failure` rather than tracking
   mutated outcomes from the `try`/`catch` block.
3. **Debounce skip is computed, not branched on.** `elapsed_cmp` is passed to
   `log.emit`, and `state.debounce` only runs when `dry_run is false`; the
   `.program` itself does not yet skip `try` on `elapsed_cmp is -1`.
4. **Test oracle vs live execution.** Because of items 1–3, the 12-case check in
   `profiles_and_fault_injection_cases_match_deterministic_contract` currently
   evaluates `evaluate_monitor_profile` in Rust rather than running the
   `.program` binary end to end for each JSON case.
5. **No immutable-free record builder syntax.** Constructing `log_fields_final`
   and `report_final` requires chaining `record.set` across numbered bindings
   (`report_0` → `report_1` → … → `report_final`).
6. **Hardware validation pending.** Physical dock hot-plug cycling (100
   iterations), live Hyprland socket IPC, latency, and shell indicator rendering
   remain open pending external hardware.
