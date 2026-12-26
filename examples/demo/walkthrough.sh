#!/usr/bin/env bash
# Walk the complete Execute lifecycle with the Omarchy-style theme refresh:
#   1. write    - stage the program and verify its declared policy header
#   2. validate - run check --json, fmt --check, and explain --json with no effects
#   3. what-if  - review the plan and its fingerprint before anything executes
#   4. confirm  - run --confirm FINGERPRINT with --record, and also with
#                 --checkpoint + --record, hitting the deterministic reload failure
#   4b. inspect - diagnose with show-run, checkpoint status, and repair --suggest
#   5. repair   - apply structured edits to the failed reload step
#   6. resume   - continue from the failed step without duplicating committed work
#   7. verify   - check the link, rendered templates, and compositor call logs
#
# No network and no models. The compositor is the fake `hyprctl` in fixtures/bin.
# Usage: bash examples/demo/walkthrough.sh   (set EXECUTE to choose the binary)
# Note: in Cargo debug builds, set EXECUTE_CHECKPOINT to a single-link bundle copy.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
execute=${EXECUTE:-execute}
execute_ckpt=${EXECUTE_CHECKPOINT:-$execute}
work=$(mktemp -d "${TMPDIR:-/tmp}/execute-demo.XXXXXX")
program="$work/theme-refresh.program"
record="$work/record"
themes="$work/themes"
link="$work/current/theme"
ckpt_program="$work/theme-refresh-checkpoint.program"
checkpoint="$work/checkpoint"
ckpt_record="$work/checkpoint-record"
ckpt_themes="$work/checkpoint-themes"
ckpt_link="$work/checkpoint-current/theme"
ckpt_log="$work/checkpoint-calls.log"
templates="$here/templates/*.tpl"
values='{"background":"#1e1e2e","foreground":"#cdd6f4"}'
export PATH="$here/fixtures/bin:$PATH"
export DEMO_LOG="$work/calls.log"

finish() {
  status=$?
  if [ "$status" -eq 0 ]; then
    rm -rf "$work"
  else
    echo "demo failed; the work folder is kept at $work" >&2
  fi
}
trap finish EXIT

fail() {
  echo "demo check failed: $*" >&2
  exit 1
}

# The demo's inputs for the record-based run, keeping its plan fingerprint identical.
run_execute() {
  verb=$1
  shift
  "$execute" "$verb" "$program" --manifest-dir "$repo/manifests" \
    --input theme_name=dark \
    --input themes_root="$themes" \
    --input current_link="$link" \
    --input templates="$templates" \
    --input values_json="$values" \
    "$@"
}

# The same demo inputs for the combined --checkpoint + --record run.
run_execute_ckpt() {
  verb=$1
  shift
  DEMO_LOG="$ckpt_log" "$execute_ckpt" "$verb" "$ckpt_program" --manifest-dir "$repo/manifests" \
    --input theme_name=dark \
    --input themes_root="$ckpt_themes" \
    --input current_link="$ckpt_link" \
    --input templates="$templates" \
    --input values_json="$values" \
    "$@"
}

echo "== 1. write: the author's program, with its policy header, goes in the work folder"
cp "$here/theme-refresh.program" "$program"
cp "$here/theme-refresh.program" "$ckpt_program"
mkdir -p "$themes" "$work/current" "$ckpt_themes" "$work/checkpoint-current"
head -n 1 "$program" | grep -q '^# execute-policy: allow reads writes process undeclared$' \
  || fail "the program does not declare its approvals"
"$execute" inspect "$program" --manifest-dir "$repo/manifests" > "$work/inspect.json" \
  || fail "inspect failed"
grep -q '"theme_name"' "$work/inspect.json" || fail "inspect omitted theme_name"

echo "== 2. validate: static checks, formatting, and effect plan with no effects"
run_execute check --json > "$work/check.json" || fail "check --json rejected the program"
grep -q '"ok": true' "$work/check.json" || fail "check --json did not report ok: true"
echo "   check --json ok"
"$execute" fmt --check "$program" >/dev/null || fail "fmt --check rejected the program"
echo "   fmt --check ok"
run_execute explain --json > "$work/explain.json" || fail "explain --json failed"
grep -q '"protocol": "execute.explain/2"' "$work/explain.json" \
  || fail "explain --json printed an unexpected protocol"
[ ! -e "$link" ] || fail "validate created the link"
echo "   explain --json ok"

echo "== 3. what-if: the plan and its fingerprint, nothing runs"
run_execute run --what-if > "$work/what-if.json" || fail "--what-if failed"
fingerprint=$(sed -n 's/.*"fingerprint": "\([0-9a-f]*\)".*/\1/p' "$work/what-if.json" | head -n 1)
[ -n "$fingerprint" ] || fail "--what-if printed no fingerprint"
[ ! -e "$link" ] || fail "--what-if created the link"
run_execute_ckpt run --what-if > "$work/ckpt-what-if.json" || fail "checkpoint --what-if failed"
ckpt_fingerprint=$(sed -n 's/.*"fingerprint": "\([0-9a-f]*\)".*/\1/p' "$work/ckpt-what-if.json" | head -n 1)
[ -n "$ckpt_fingerprint" ] || fail "checkpoint --what-if printed no fingerprint"
[ ! -e "$ckpt_link" ] || fail "checkpoint --what-if created the link"
echo "   fingerprint $fingerprint"

echo "== 4. confirm: run exactly the plan that was reviewed, with a run record and checkpoint"
if run_execute run --confirm "$fingerprint" --record "$record" 2>"$work/failed.err"; then
  fail "the reload was expected to fail"
fi
grep -q "reload failed" "$work/failed.err" || fail "the failure is not the reload"
[ -f "$record/run.json" ] || fail "the run record was not written"
[ "$(readlink "$link")" = "$themes/dark" ] || fail "the link swap did not happen before the failure"

if run_execute_ckpt run --confirm "$ckpt_fingerprint" --checkpoint "$checkpoint" --record "$ckpt_record" \
  2>"$work/ckpt-failed.err"; then
  fail "the checkpointed reload was expected to fail"
fi
grep -q "reload failed" "$work/ckpt-failed.err" || fail "the checkpointed failure is not the reload"
[ -f "$ckpt_record/run.json" ] || fail "the combined run record was not written"
[ -f "$checkpoint/journal.json" ] || fail "the checkpoint journal was not written"
[ "$(readlink "$ckpt_link")" = "$ckpt_themes/dark" ] || fail "the checkpointed link swap did not happen"
echo "   the reload failed; the link already points at $themes/dark"
echo "   run record: $record/run.json"
echo "   checkpoint: $checkpoint/journal.json (linked to $ckpt_record/run.json)"

echo "== 4b. inspect: diagnose the failure from the run record and checkpoint"
"$execute" show-run "$record" > "$work/show-run.txt" || fail "show-run failed"
grep -q '^result: failed$' "$work/show-run.txt" || fail "show-run did not report failure"
grep -q 'failed step: .*line 23.*"hyprctl"' "$work/show-run.txt" \
  || fail "show-run did not identify the failed hyprctl step"

"$execute_ckpt" show-run "$ckpt_record" > "$work/ckpt-show-run.txt" || fail "show-run on combined record failed"
grep -q '^checkpoint lineage: ' "$work/ckpt-show-run.txt" \
  || fail "combined show-run did not report checkpoint lineage"
grep -q "^checkpoint directory: $checkpoint$" "$work/ckpt-show-run.txt" \
  || fail "combined show-run did not link the checkpoint directory"

"$execute_ckpt" checkpoint status "$checkpoint" > "$work/checkpoint-status.txt" \
  || fail "checkpoint status failed"
grep -q '^status: failed$' "$work/checkpoint-status.txt" \
  || fail "checkpoint status did not report failed"
grep -q 'retry_safe=false' "$work/checkpoint-status.txt" \
  || fail "checkpoint status did not report retry_safe=false"
grep -q '^resume action: requires_retry_uncertain$' "$work/checkpoint-status.txt" \
  || fail "checkpoint status did not report requires_retry_uncertain"

"$execute_ckpt" repair "$checkpoint" --suggest --manifest-dir "$repo/manifests" > "$work/suggest.txt" \
  || fail "repair --suggest failed"
grep -q '^strategy: manual_inspection$' "$work/suggest.txt" \
  || fail "repair --suggest did not recommend manual_inspection"
grep -q 'uncertain=true' "$work/suggest.txt" \
  || fail "repair --suggest did not note uncertain outcome"
grep -q '^nothing was written$' "$work/suggest.txt" \
  || fail "repair --suggest should be read-only"
echo "   show-run, checkpoint status (status: failed), and repair --suggest ok"

echo "== 5. repair: retry the failed reload with --recover, as a structured edit"
line=$(grep -n '^run "hyprctl"' "$program" | head -n 1 | cut -d: -f1)
[ -n "$line" ] || fail "the reload line was not found"
"$execute" repair --from-record "$record" --program "$program" --manifest-dir "$repo/manifests" \
  --op "replace-command $line run \"hyprctl\" with arguments [\"reload\", \"--recover\"]" \
  > "$work/repair.out" || fail "the repair was refused"
grep -q "repair 1 applied" "$work/repair.out" || fail "the repair was not recorded"
[ -f "$record/repairs.jsonl" ] || fail "the repair was not written beside the record"

ckpt_line=$(grep -n '^run "hyprctl"' "$ckpt_program" | head -n 1 | cut -d: -f1)
[ -n "$ckpt_line" ] || fail "the checkpointed reload line was not found"
"$execute_ckpt" repair "$checkpoint" --manifest-dir "$repo/manifests" \
  --op "replace-command $ckpt_line run \"hyprctl\" with arguments [\"reload\", \"--recover\"]" \
  > "$work/ckpt-repair.out" || fail "the checkpoint repair was refused"
grep -q "repair 1 applied" "$work/ckpt-repair.out" || fail "the checkpoint repair was not recorded"
[ -f "$checkpoint/repairs.jsonl" ] || fail "the repair was not written beside the checkpoint"
echo "   applied structured repair 1 to both flows"

echo "== 6. resume: continue from the failed step without duplicating committed work"
# The record resume takes its inputs from the record and replays the completed prefix.
out=$("$execute" resume "$program" --from-record "$record" --manifest-dir "$repo/manifests") \
  || fail "the resumed run failed"
printf '%s\n' "$out" | grep -q "theme dark active" || fail "the resumed run did not finish"

# The checkpoint resume explicitly retries the uncertain reload step and keeps the
# already-committed theme directory, rendered templates, and symlink swap.
ckpt_out=$(run_execute_ckpt resume --checkpoint "$checkpoint" --retry-uncertain) \
  || fail "the checkpointed resume failed"
printf '%s\n' "$ckpt_out" | grep -q "theme dark active" \
  || fail "the checkpointed resume did not finish"
"$execute_ckpt" checkpoint status "$checkpoint" > "$work/checkpoint-after.txt" \
  || fail "checkpoint status after resume failed"
grep -q '^status: completed$' "$work/checkpoint-after.txt" \
  || fail "checkpoint status after resume did not report completed"
grep -q '^unresolved uncertain: 0$' "$work/checkpoint-after.txt" \
  || fail "checkpoint still had unresolved uncertain steps after resume"
echo "   resumed cleanly (status: completed)"

echo "== 7. verify: the links, the rendered files, and the compositor calls"
[ "$(readlink "$link")" = "$themes/dark" ] || fail "the link does not point at the new theme"
grep -q '#1e1e2e' "$themes/dark/alacritty.toml" || fail "alacritty template was not rendered"
grep -q '#cdd6f4' "$themes/dark/mako.conf" || fail "mako template was not rendered"
reloads=$(grep -c '^hyprctl reload' "$DEMO_LOG" || true)
[ "$reloads" -eq 2 ] || fail "expected two reload calls, saw $reloads"

[ "$(readlink "$ckpt_link")" = "$ckpt_themes/dark" ] \
  || fail "the checkpointed link does not point at the new theme"
grep -q '#1e1e2e' "$ckpt_themes/dark/alacritty.toml" \
  || fail "checkpointed alacritty template was not rendered"
grep -q '#cdd6f4' "$ckpt_themes/dark/mako.conf" \
  || fail "checkpointed mako template was not rendered"
ckpt_reloads=$(grep -c '^hyprctl reload' "$ckpt_log" || true)
[ "$ckpt_reloads" -eq 2 ] || fail "expected two checkpointed reload calls, saw $ckpt_reloads"
echo "   link -> $themes/dark, $reloads reload calls, rendered files present"
echo "walkthrough complete"
