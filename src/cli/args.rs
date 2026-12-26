//! The parsed command line: one value per option, filled by the parser.

use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub(crate) struct Args {
    pub(crate) inputs: BTreeMap<String, String>,
    /// Ordered `--input NAME=VALUE` pairs (preserving repeats for list inputs).
    pub(crate) input_pairs: Vec<(String, String)>,
    /// `--answers FILE`: a JSON object of answers for declared prompts and inputs.
    pub(crate) answers: Option<PathBuf>,
    pub(crate) program_arguments: Vec<String>,
    /// True when program arguments followed an explicit `--` separator, so a
    /// leading `--help` is data for the program rather than a help request.
    pub(crate) program_arguments_literal: bool,
    pub(crate) json: bool,
    /// `check --json=compact`: the check result on one line, from `render_check_compact`.
    pub(crate) json_compact: bool,
    /// `check --explain CODE`: print the published diagnostic entry.
    pub(crate) diagnostic_explain: Option<String>,
    pub(crate) resolve: bool,
    pub(crate) explain_version: Option<u8>,
    /// Categories approved with `explain --json --allow`. Empty means no gate.
    pub(crate) allow: Vec<String>,
    /// `run --what-if`: print the plan and its fingerprint, and run nothing.
    pub(crate) what_if: bool,
    /// `run --confirm FINGERPRINT`: run only if the plan still has this fingerprint.
    pub(crate) confirm: Option<String>,
    /// `run --confirm-report FILE`: a saved what-if report. When `--confirm` does not
    /// match, its plan is compared with the current one and the differences are printed.
    #[cfg_attr(not(feature = "agent-advisory"), allow(dead_code))]
    pub(crate) confirm_report: Option<PathBuf>,
    /// `run|resume --model-fixtures DIR`: replay model calls from DIR. Wins over
    /// `EXECUTE_MODEL_FIXTURES`.
    pub(crate) model_fixtures: Option<String>,
    /// `run|resume --model-budget calls=N,tokens=N,seconds=N`: a limit on the run's model
    /// calls. Wins over `EXECUTE_MODEL_BUDGET`.
    pub(crate) model_budget: Option<String>,
    /// `explain --json --policy-header`: merge the program's `# execute-policy:`
    /// header into the gate's approved categories.
    pub(crate) policy_header: bool,
    /// `run --single-instance LOCK`: refuse to run while another run holds LOCK.
    pub(crate) single_instance: Option<PathBuf>,
    pub(crate) github: bool,
    pub(crate) deny_warnings: bool,
    /// `check --fix`: apply the machine fixes of the check diagnostics and write the file.
    pub(crate) fix: bool,
    /// `check --stdin` or `check -`: the program text is read from standard input, and
    /// `file` is the name given by `--path` (or `<stdin>`) for messages and resolution.
    pub(crate) stdin: bool,
    /// The text read from standard input for `check --stdin`, filled before the check runs.
    pub(crate) stdin_source: Option<String>,
    pub(crate) command: &'static str,
    pub(crate) file: PathBuf,
    /// `check FILE...`: the files after the first one, which is `file`.
    pub(crate) extra_files: Vec<PathBuf>,
    pub(crate) manifest_dir: Option<PathBuf>,
    pub(crate) manifest_catalog: Option<PathBuf>,
    pub(crate) capability_policy: Option<PathBuf>,
    pub(crate) execution_mode: Option<flow::capabilities::ExecutionMode>,
    pub(crate) data_flow_policy: Option<PathBuf>,
    pub(crate) cache_dir: Option<PathBuf>,
    pub(crate) checkpoint_dir: Option<PathBuf>,
    /// `resume --from-record DIR`: replay the record's completed prefix.
    pub(crate) from_record_dir: Option<PathBuf>,
    pub(crate) retry_uncertain: bool,
    /// `run --now EPOCH` / `resume --now EPOCH`: pin the injectable clock
    /// that `time.now` reads to a fixed Unix epoch second. Overrides
    /// `EXECUTE_NOW` for this process.
    pub(crate) now: Option<i64>,
    pub(crate) once: bool,
    pub(crate) trace: bool,
    pub(crate) headless: bool,
    pub(crate) max_output_bytes: usize,
    pub(crate) max_loop_iterations: usize,
    pub(crate) max_runs: Option<usize>,
    pub(crate) missed_ticks: Option<String>,
    pub(crate) max_catch_up: Option<usize>,
    pub(crate) calendar_dedup: Option<String>,
    /// `run --schedule-state FILE`: keep the trigger's cron progress in FILE so a
    /// restart handles the minutes that passed while the service was stopped.
    pub(crate) schedule_state: Option<PathBuf>,
    pub(crate) command_timeout: Option<std::time::Duration>,
    pub(crate) fs_timeout: Option<std::time::Duration>,
    pub(crate) drain_timeout: Option<std::time::Duration>,
    pub(crate) total_timeout: Option<std::time::Duration>,
    /// `run --kill-grace-ms N`: polite-signal grace before SIGKILL on
    /// cancellation or timeout (issue #525). `None` selects
    /// `DEFAULT_KILL_GRACE`; zero requests an immediate SIGKILL.
    pub(crate) kill_grace: Option<std::time::Duration>,
    pub(crate) max_record_bytes: usize,
    pub(crate) max_record_bytes_set: bool,
    pub(crate) record_dir: Option<PathBuf>,
    /// `run --control`: host the finite program under a live control endpoint.
    pub(crate) control: bool,
    /// `run --control --break-at LINE`: pause before these source lines from the start.
    pub(crate) break_at: Vec<usize>,
    /// `run --control --agent-policy FILE`: require this agent policy on the endpoint.
    #[cfg_attr(not(feature = "live"), allow(dead_code))]
    pub(crate) agent_policy: Option<PathBuf>,
    /// `run --control --allow-unauthenticated`: legacy same-user endpoint mode.
    #[cfg_attr(not(feature = "live"), allow(dead_code))]
    pub(crate) allow_unauthenticated: bool,
    /// `run --events document|jsonl`: graph terminal-event rendering. `document`
    /// keeps the closing `execute.graph-run/1` document; `jsonl` prints one
    /// `execute.graph-event/1` line per event as it arrives. Unset means
    /// `jsonl` for graphs with persistent nodes, `document` otherwise.
    #[cfg_attr(not(feature = "graph"), allow(dead_code))]
    pub(crate) events: Option<String>,
}
