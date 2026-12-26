# Demo: an Omarchy-style theme refresh

This demo runs a theme refresh end to end with fake desktop tools. It touches no real
compositor and needs no network and no models. The fake `hyprctl` lives in
`fixtures/bin/`.

`theme-refresh.program` does four things:

1. Creates a theme directory and renders `templates/*.tpl` into it with `text.render`.
2. Points the current-theme link at the new directory with `fs.ensure_symlink`.
3. Reloads the compositor with `hyprctl reload`. This is the step that can fail.
4. Prints the active theme.

Its leading `# execute-policy: allow reads writes process undeclared` header declares the categories the
author intends to use: the program reads templates, writes files and starts a process. The header never approves
anything; approvals come only from `--allow`. The direct commands
`hyprctl` and `printf` state no effects of their own, so the gate counts them as
`undeclared`, and the header declares them openly. The reload fails until
the config is fixed, so a run stops there, and the run record and checkpoint let the run
continue after a repair without duplicating already-committed work.

## Run the whole loop

```sh
bash examples/demo/walkthrough.sh
```

The script uses the `execute` on your `PATH`; set `EXECUTE` to choose another binary.
It runs with `set -euo pipefail` in a private scratch directory (cleaned up on success,
never mutating host files), prints one numbered heading per step, and exits non-zero
at the first step that does not behave as expected. It walks:

1. **write**: the program, with its policy header, goes into the work folder, and
   `execute inspect` reports its five declared inputs.
2. **validate**: `execute check --json`, `execute fmt --check`, and `execute explain --json`
   validate syntax, formatting, and the resolved effect plan with no side effects.
3. **what-if**: `execute run --what-if` prints the plan and its fingerprint. Nothing runs.
4. **confirm**: `execute run --confirm FINGERPRINT --record DIR` runs exactly the plan
   that was reviewed and writes a run record to `DIR`. A second isolated run combines
   `--checkpoint CKPT --record DIR` to link the run record to a checkpoint lineage. Both
   stop deterministically at `hyprctl reload`, after the link already points at the new theme.
4b. **inspect**: `execute show-run` diagnoses the failed step (and shows the linked
   checkpoint lineage on the combined run), `execute checkpoint status` reports
   `status: failed` and `retry_safe=false`, and `execute repair CKPT --suggest` gives a
   read-only recovery recommendation (`nothing was written`).
5. **repair**: `execute repair --from-record DIR --program FILE --op 'replace-command LINE ...'`
   (and `execute repair CKPT --op 'replace-command LINE ...'` for the checkpointed run)
   retries the reload with `--recover`. Each repair is a validated text edit logged in
   `repairs.jsonl`. Only the failed step and the steps after it may change.
6. **resume**: `execute resume FILE --from-record DIR` replays the completed prefix from
   the record without re-running it (taking inputs from the record), and
   `execute resume FILE --checkpoint CKPT --retry-uncertain` finishes the checkpointed
   run from the failed reload.
7. **verify**: both symlinks, both rendered templates (`alacritty.toml` and `mako.conf`),
   and the compositor call logs (exactly 2 reload calls per flow: the failing reload and
   the `--recover` retry) are checked.

The fake compositor accepts `reload --recover`, which is the repair the walkthrough
applies. Setting `DEMO_RELOAD_OK=1` also makes it succeed, as a hand fix would.

> Note on running straight from a Cargo build tree: Cargo hard-links
> `target/{debug,release}/execute-applet` to `deps/`, which the trusted-input gate
> refuses when running `--checkpoint` (`has extra hardlinks; only a single link is trusted`).
> Installed binaries have single-link helpers. In CI, `tests/demo_walkthrough.rs` passes
> `EXECUTE_CHECKPOINT` pointing at single-link copies staged in a temporary directory
> (matching `tests/common/staged_helpers.rs`), and keeps `EXECUTE` on the default binary
> because unstripped debug builds of `execute-applet` exceed the 64 MiB record binary-identity
> limit (`repair --from-record` refuses `oversize:<bytes>` markers). In the combined
> `--checkpoint` + `--record` flow, `walkthrough.sh` repairs via `execute repair CKPT` and
> resumes via `execute resume --checkpoint --retry-uncertain`.

## Inputs

| Input | Meaning |
| --- | --- |
| `theme_name` | Directory name for the theme, for example `dark`. |
| `themes_root` | Directory that holds the theme directories. |
| `current_link` | Path of the current-theme symbolic link. |
| `templates` | Glob of templates, for example `examples/demo/templates/*.tpl`. |
| `values_json` | JSON object of template values, for example `{"background":"#1e1e2e","foreground":"#cdd6f4"}`. |

Each input carries a `described as` description, which `execute inspect` reports.

## The same steps by hand

Run these from the repository root. `PATH` gets the fake tools first, and `DEMO_LOG`
records their calls.

```sh
export PATH="$PWD/examples/demo/fixtures/bin:$PATH"
demo_root=$(mktemp -d "${TMPDIR:-/tmp}/execute-demo-manual.XXXXXX")
export DEMO_LOG="$demo_root/demo.log"
mkdir -p "$demo_root/themes" "$demo_root/current"
program="$demo_root/theme-refresh.program"
cp examples/demo/theme-refresh.program "$program"
templates="$PWD/examples/demo/templates/*.tpl"
values_json='{"background":"#1e1e2e","foreground":"#cdd6f4"}'

# This function uses POSIX shell argument passing, so each input remains one
# argument in sh, Bash and zsh. The quoted glob is passed literally to fs.glob.
with_demo_inputs() {
  "$@" \
    --input theme_name=dark \
    --input "themes_root=$demo_root/themes" \
    --input "current_link=$demo_root/current/theme" \
    --input "templates=$templates" \
    --input "values_json=$values_json"
}

execute inspect "$program"
with_demo_inputs execute check "$program" --json
execute fmt --check "$program"
with_demo_inputs execute explain "$program" --json
with_demo_inputs execute run "$program" --what-if
with_demo_inputs execute run "$program" --confirm FINGERPRINT --record "$demo_root/record"
execute show-run "$demo_root/record"
execute repair --from-record "$demo_root/record" --program "$program" \
  --op 'replace-command 23 run "hyprctl" with arguments ["reload", "--recover"]'
execute resume "$program" --from-record "$demo_root/record"
```

Replace `FINGERPRINT` with the fingerprint that `--what-if` printed. The line number in
the repair is the `run "hyprctl"` line of the program. The walkthrough finds it with `grep`.

To also attach a checkpoint lineage on a fresh copy, pass `--checkpoint "$demo_root/checkpoint"`
alongside `--record "$demo_root/ckpt-record"`, then inspect with:

```sh
execute show-run "$demo_root/ckpt-record"
execute checkpoint status "$demo_root/checkpoint" --json
execute repair "$demo_root/checkpoint" --suggest --format json
execute repair "$demo_root/checkpoint" \
  --op 'replace-command 23 run "hyprctl" with arguments ["reload", "--recover"]'
with_demo_inputs execute resume "$program" --checkpoint "$demo_root/checkpoint" --retry-uncertain
```

## What exists and what does not

- `check` validates the program. `check --json` prints the diagnostic record, and each
  diagnostic may carry suggested fixes. `fmt --check` verifies canonical formatting.
- `explain` prints one line per resolved step. `explain --json` gives the same plan as
  JSON, and `--policy-header` makes the program's policy header a declaration: any category
  it does not declare is a violation.
- `run --record DIR` writes a run record. `run --checkpoint CKPT --record DIR` combines both
  and links the record to the checkpoint directory and lineage digest.
- `show-run DIR [--json]` inspects a run record (failed step, timing, policy decisions, and
  any linked checkpoint lineage). `checkpoint status DIR [--json]` inspects a checkpoint
  journal. `repair CKPT --suggest [--format text|json]` emits a read-only recovery strategy.
- `repair --from-record DIR` edits the failed suffix of the program, and
  `resume --from-record DIR` restarts from the failed step while replaying completed steps.
  `repair CKPT` and `resume --checkpoint CKPT --retry-uncertain` perform the same loop
  against a checkpoint directory.
- The fake `hyprctl` stands in for the compositor. A real reload needs a running
  Hyprland session, which CI does not have.
- The CI tests run the walkthrough (`tests/demo_walkthrough.rs`) and the step-by-step
  checks (`tests/lane_a_demo.rs`) on Unix only, because the fake tool is a shell script.
  On other platforms those tests are skipped.
