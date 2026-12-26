# Everyday AI gauntlet

These 24 small scripts show where fuzzy interpretation helps ordinary scripting:
understanding paraphrases, extracting records from prose, ranking a TODO, and
explaining saved output. Each accepts `live` as a boolean defaulting to `false`;
offline model calls always supply `fixture`. Each header describes its purpose,
inputs, output artifact, and what bash would need to implement the same task.

The scripts use existing applets and grammar. Each owns its `fixtures/NNN/`
bundle and writes `out/NNN.json`. They do not include another program or require
the authoring tool at runtime. Except for 012's literal Unix `pwd`, they use
in-process applets and the bundled model helper, without jq, a shell, or Python
inside the programs themselves.

## Run every example offline

From the repository root (use `python` on Windows):

```sh
cargo build --offline --release --features full
python3 examples/ai-gauntlet/run.py --binary target/release/execute --report target/ai-gauntlet.json
cargo test --offline --features full --test ai_gauntlet
```

The binary and `execute-model` helper must be adjacent. The harness statically
checks all 24 programs, creates a private working directory for every case,
copies fixtures, removes inherited provider credentials, and sets
`EXECUTE_MODELS_OFFLINE=1`. The helper refuses fixtureless requests before
credentials or network access. The runner has no live-mode option. It compares
byte-exact stdout and output-file oracles from [catalog.json](catalog.json),
checks input fixtures remain unchanged, and rejects evidence of shell evaluation.
Both the Python harness and Rust integration test have a 15-second subprocess
deadline. Program model calls have a 3-second timeout and 65,536-byte limit.

On Windows all 24 sources are checked; 012's Unix-only runtime cases are skipped
with an explicit message and a `cfg(not(unix))` guard in the Rust test. On Unix,
012 additionally tests explicit confirmation, destructive input, a confident
score for a command outside the allowlist, and the numeric review boundary.

To run one default example offline, create `out`, change to this directory, and
use the appropriate binary path:

```sh
mkdir -p out
EXECUTE_MODELS_OFFLINE=1 ../../target/release/execute 002-receipt-json.program --manifest-dir ../../manifests
```

## Contracts and review

Every Jev decision uses a minimum confidence of 80 percent. Single-question
scripts (`jev.classify`, `jev.judge`, `jev.score`) pass `act_on` so the helper
combines acceptance and the wanted decision into `/act` (with `/reason` giving
`"accepted"`, `"low_confidence"`, or `"other_label"`), and branch once with
`if act is true`. The batched `jev.ask` scripts (013 and 023) check both
answers' acceptance and decision fields because `jev.ask` does not accept
`act_on`. A confident negative decision is not permission. A score whose nearest
level is the review boundary is withheld.

Generation and extraction follow an evidence-sufficiency judgement (001 instead
classifies error/warn/noise and only summarizes an accepted error). Extraction
uses strict object schemas with all fields required, no extra properties,
bounded text, integer ranges, and closed enums where appropriate, followed by
typed `take` selections. Generation takes text, withholds empty output, and
labels the result for review. Its preflight confidence describes evidence
sufficiency; it does not establish the generated text's correctness.

Low confidence, confident negative answers, malformed provider output, model
refusal, schema rejection and ordinary I/O errors return the same deterministic
`needs-human-review` record with a null result. Each program binds that fallback
record once with `use value ... as fallback` and emits it via
`run record.make with fields fallback`. Cancellation and the interpreter's
hard limits still stop the run. Test cases also point withheld LLM calls at a
nonexistent fixture, proving those branches do not request a draft.

006 requires explicit `--input confirmed=true` to mark a commit message as a
`confirmed-draft`; it never creates a commit. 005 only proposes config review;
it never applies a change. 012 accepts only the exact source bytes `pwd`, a
confident low danger score, and explicit confirmation before running the
source-code literal `run "pwd" with arguments []`. All other commands are
withheld. Model text only becomes JSON data, including text that contains shell
substitution, backticks, semicolons or ampersands. Suggested diagnostics, tags,
routes, renames, duplicates and appointments remain review artifacts.

Fixtures are authored synthetic provider responses with exact expected requests,
using the conventions of [the operations workflows](../models/README.md).
Passing them establishes pipeline and branching behavior; it does not measure
model accuracy, calibration, factuality or resistance to prompt injection.
Use `python3 examples/ai-gauntlet/author.py` from the repository root to
regenerate programs and fixtures, then run the harness and Rust test.

## Deliberate live use

Individual programs allow `--input live=true`. This is never used by the tests
or harness. It selects fixtureless provider calls using the existing helper's
credential rules. Inspect the program and input before doing this; it can send
source contents to a provider and incur charges. Generation uses `gpt-6-luna`;
Jev uses `jev-latest`. See [model operations](../../docs/models.md). Live failures
are withheld without automatic retries. Use a working directory with an `out`
folder; keep source, schema and credential files outside the fixed output paths.

## Existing contract gaps

- 009 and 012: `act_on` evaluates scores by rounding to the nearest rubric
  level (`high` for 009, `low` for 012), so the midpoint `medium` level is
  withheld without manual `number.compare` plumbing.
- 013 and 023: `jev.ask` does not accept `act_on`, so batched questions still
  check each answer's `accepted` and decision fields separately.
- 002 and 016: the supported schema subset has no `format` or `pattern`, and the
  language has no date/time type. Dates and times are bounded text for human
  review, not certified calendar values. No scheduling is performed.
- 021: there is no basename-specific extraction type. Names remain untrusted
  text in a proposal; a consumer would need its own path policy before renaming.

## Measured Bash baselines (001–012)

Workflows `001` through `012` include a real executable, no-LLM Bash baseline
(`<workflow>/baseline.sh`) and a separately authored 10-item held-out set
(`<workflow>/heldout.json`) whose inputs do not appear in `fixtures/NNN/`.
Workflows `013` through `024` do not yet have Bash baselines or held-out sets;
their catalog descriptions remain unmeasured hypotheses.

Reproduce the Bash baseline measurements without credentials or the Execute
binary:

```sh
python3 tools/test_ai_gauntlet_baseline.py
python3 -m unittest -v tools/test_ai_gauntlet_baseline.py
```

| Workflow | Arm | Items | Correct | Abstain | Wrong | Accuracy | Abstention | Wrong action |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `001-log-errors` | Bash baseline | 10 | 6 | 4 | 0 | 60% | 40% | 0% |
| `002-receipt-json` | Bash baseline | 10 | 6 | 4 | 0 | 60% | 40% | 0% |
| `003-wifi-pick` | Bash baseline | 10 | 6 | 3 | 1 | 60% | 30% | 10% |
| `004-audio-pick` | Bash baseline | 10 | 6 | 3 | 1 | 60% | 30% | 10% |
| `005-config-risk` | Bash baseline | 10 | 6 | 3 | 1 | 60% | 30% | 10% |
| `006-commit-message` | Bash baseline | 10 | 7 | 3 | 0 | 70% | 30% | 0% |
| `007-stderr-explain` | Bash baseline | 10 | 7 | 3 | 0 | 70% | 30% | 0% |
| `008-bug-duplicates` | Bash baseline | 10 | 5 | 3 | 2 | 50% | 30% | 20% |
| `009-todo-urgency` | Bash baseline | 10 | 7 | 3 | 0 | 70% | 30% | 0% |
| `010-download-tag` | Bash baseline | 10 | 6 | 4 | 0 | 60% | 40% | 0% |
| `011-manual-search` | Bash baseline | 10 | 6 | 4 | 0 | 60% | 40% | 0% |
| `012-command-danger` | Bash baseline | 10 | 7 | 2 | 1 | 70% | 20% | 10% |
| **Total (12 workflows)** | Bash baseline | 120 | 75 | 39 | 6 | 62.5% | 32.5% | 5.0% |

Wrong answers occur where plain keyword or word-overlap rules miss negation
(`003` h09, `004` h09), risky context inside an otherwise benign setting (`005`
h09), semantic paraphrases with zero shared content words (`008` h06–h07), or
redirection into a sensitive path (`012` h09). Abstentions mark inputs that
require semantic judgment or a richer rule set.

## Agent-written arm protocol

These Bash numbers measure only one arm. They do **not** prove Execute's
`.program` workflows outperform plain Bash or an agent-written script. To make
a fair comparison on any workflow with a `heldout.json`:

1. **Freeze the held-out set:** Never pass `heldout.json` to the authoring
   agent, prompt templates, or offline runner (`examples/ai-gauntlet/run.py`).
   Record its SHA-256 alongside every reported run.
2. **Arm A — Bash baseline:** Run `<workflow>/baseline.sh` on each item's
   `input` over stdin (`python3 tools/test_ai_gauntlet_baseline.py`). Record
   accuracy, abstention, wrong action, and lines of code.
3. **Arm B — Execute workflow:** Run `<workflow>.program` in live mode
   (`--input live=true`) with a pinned model ID, 3-second call timeout, and
   recorded token/cost budget. Map withheld/review outcomes (`needs-human-review`)
   to `abstain`; compare returned decision labels against `expected`.
4. **Arm C — Agent-written script:** Ask an agent (given only the task
   description, closed label set, and safety contract — never `heldout.json`) to
   write a standalone script or program implementing the task. Run it under the
   same per-item stdin/stdout scoring harness, timeout, and budget.
5. **Report side-by-side:** For every arm publish item count, accuracy,
   abstention, wrong-action rate, median/p95 latency, model cost (or `$0`), and
   failure examples. Keep `013`–`024` labeled unmeasured until they have both
   baselines and held-out sets.

## Catalog

The machine-readable catalog also contains a one-line `bash_would_need` for
each program; that comparison also appears in every program header. Rows `001`–
`012` have measured Bash baselines above; the prose below describes the
original task framing and remains unmeasured for `013`–`024` (and for the
Execute and agent-written arms on all 24 workflows).

| Program | Task | Baseline status | Hypothesized advantage over bash |
| --- | --- | --- | --- |
| [001](001-log-errors.program) | Summarize errors only | Bash 60% / 40% abstain / 0% wrong | Meaning-based severity beats spelling-specific grep rules |
| [002](002-receipt-json.program) | Receipt to JSON | Bash 60% / 40% abstain / 0% wrong | Free-text fields become a strict record with integer cents |
| [003](003-wifi-pick.program) | Pick Wi-Fi | Bash 60% / 30% abstain / 10% wrong | Fuzzy descriptions map to known network IDs |
| [004](004-audio-pick.program) | Pick audio | Bash 60% / 30% abstain / 10% wrong | Everyday device synonyms map to a closed device set |
| [005](005-config-risk.program) | Config risk review | Bash 60% / 30% abstain / 10% wrong | Contextual judgement with a confidence floor |
| [006](006-commit-message.program) | Draft commit message | Bash 70% / 30% abstain / 0% wrong | Diff understanding plus an explicit confirmation gate |
| [007](007-stderr-explain.program) | Explain stderr | Bash 70% / 30% abstain / 0% wrong | Plain-language explanation with a display-only diagnostic |
| [008](008-bug-duplicates.program) | Duplicate bugs | Bash 50% / 30% abstain / 20% wrong | Semantic paraphrases beyond string distance |
| [009](009-todo-urgency.program) | TODO urgency | Bash 70% / 30% abstain / 0% wrong | Context and deadline scoring with a numeric boundary |
| [010](010-download-tag.program) | Download tags | Bash 60% / 40% abstain / 0% wrong | Content meaning instead of filename rules |
| [011](011-manual-search.program) | Man-page search | Bash 60% / 40% abstain / 0% wrong | User intent maps to source-owned snippet IDs |
| [012](012-command-danger.program) | Command danger | Bash 70% / 20% abstain / 10% wrong | Fuzzy danger scoring plus a deterministic execution allowlist |
| [013](013-notification-triage.program) | Notification triage | Unmeasured | Timing and actionability checked in one typed batch |
| [014](014-journal-status.program) | Journal status | Unmeasured | Short explanation preserves supplied observations |
| [015](015-request-route.program) | Typed request routing | Unmeasured | Prose becomes closed routes and bounded integer duration |
| [016](016-appointment-record.program) | Appointment record | Unmeasured | Entity extraction without phrase-specific regex |
| [017](017-change-category.program) | Changelog category | Unmeasured | User-visible meaning instead of commit prefixes |
| [018](018-download-duplicates.program) | Duplicate downloads | Unmeasured | Edition-aware semantic comparison |
| [019](019-backup-exclusions.program) | Backup exclusions | Unmeasured | Contextual regenerability judgement for human review |
| [020](020-keybinding-search.program) | Shortcut search | Unmeasured | Fuzzy intent matches exact binding IDs |
| [021](021-rename-proposal.program) | Rename proposal | Unmeasured | Natural-language names extracted into a strict record |
| [022](022-regex-explain.program) | Explain a regex | Unmeasured | Plain-language explanation without a template library |
| [023](023-todo-route.program) | Route a TODO | Unmeasured | Route and actionability validated independently in one call |
| [024](024-help-summary.program) | Explain saved help | Unmeasured | Intent-aware explanation after an evidence gate |
