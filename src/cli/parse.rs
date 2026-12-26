//! Argument parsing: the option table that turns the command line into `Args`.

use super::args::Args;
use crate::{print_help, usage};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// Parse command line arguments. `None` means help or version was printed.
pub(crate) fn parse_args(arguments: &[String]) -> Result<Option<Args>> {
    if arguments.is_empty() {
        print_help()?;
        bail!("a command is required");
    }
    let (command, first_argument) = match arguments.first().map(String::as_str) {
        Some("check") => ("check", 1),
        Some("explain") => ("explain", 1),
        Some("inspect") => ("inspect", 1),
        Some("run") => ("run", 1),
        Some("resume") => ("resume", 1),
        Some(_) => ("run", 0),
        None => {
            print_help()?;
            bail!("a workflow file is required");
        }
    };

    let mut file = None;
    let mut json = false;
    let mut json_compact = false;
    let mut diagnostic_explain = None;
    let mut deny_warnings = false;
    let mut fix = false;
    let mut fix_dry_run = false;
    let mut fix_only: BTreeSet<String> = BTreeSet::new();
    let mut stdin = false;
    let mut stdin_path: Option<PathBuf> = None;
    let mut extra_files: Vec<PathBuf> = Vec::new();
    let mut resolve = false;
    let mut explain_version = None;
    #[cfg(feature = "agent-advisory")]
    let mut allow = Vec::new();
    #[cfg(not(feature = "agent-advisory"))]
    let allow = Vec::new();
    let mut what_if = false;
    let mut confirm = None;
    let mut confirm_report: Option<PathBuf> = None;
    let mut model_fixtures: Option<String> = None;
    let mut model_fixtures_flag: Option<&str> = None;
    let mut model_budget: Option<String> = None;
    let mut policy_header = false;
    let mut single_instance = None;
    let mut github = false;
    let mut inputs = BTreeMap::new();
    let mut input_pairs: Vec<(String, String)> = Vec::new();
    let mut answers: Option<PathBuf> = None;
    let mut program_arguments = Vec::new();
    let mut program_arguments_literal = false;
    let mut manifest_dir = None;
    let mut manifest_catalog = None;
    let mut capability_policy = None;
    let mut execution_mode = None;
    let mut data_flow_policy = None;
    let mut cache_dir = None;
    let mut checkpoint_dir = None;
    let mut from_record_dir = None;
    let mut record_dir = None;
    let mut retry_uncertain = false;
    let mut now: Option<i64> = None;
    let mut once = false;
    let mut trace = false;
    let mut headless = false;
    let mut max_output_bytes = 16 * 1024 * 1024;
    let mut max_output_seen = false;
    let mut max_loop_iterations = flow::runtime::DEFAULT_MAX_LOOP_ITERATIONS;
    let mut max_loop_seen = false;
    let mut max_runs = None;
    let mut missed_ticks = None;
    let mut max_catch_up = None;
    let mut calendar_dedup = None;
    let mut schedule_state: Option<PathBuf> = None;
    let mut command_timeout = None;
    let mut fs_timeout = None;
    let mut drain_timeout = None;
    let mut total_timeout = None;
    let mut kill_grace = None;
    let mut max_record_bytes = 65_536;
    let mut max_record_bytes_seen = false;
    let mut control = false;
    let mut break_at: Vec<usize> = Vec::new();
    let mut agent_policy = None;
    let mut allow_unauthenticated = false;
    let mut events: Option<String> = None;
    let mut index = first_argument;
    while index < arguments.len() {
        let argument = &arguments[index];
        match argument.as_str() {
            "--" => {
                index += 1;
                if file.is_none() {
                    let argument = arguments
                        .get(index)
                        .context("missing workflow file after --")?;
                    file = Some(workflow_path(argument)?);
                    index += 1;
                    // Shebang form: `--` came from the interpreter line. A second
                    // `--` makes the following arguments literal, including `--help`.
                    if arguments.get(index).is_some_and(|a| a == "--") {
                        program_arguments_literal = true;
                        index += 1;
                    }
                } else {
                    // An explicit separator after the file: arguments are literal.
                    program_arguments_literal = true;
                }
                program_arguments.extend_from_slice(&arguments[index..]);
                break;
            }
            "--json" if command == "check" || command == "explain" => {
                if json {
                    bail!("--json may be specified only once");
                }
                json = true;
            }
            "--json=compact" if command == "check" => {
                if json {
                    bail!("--json=compact cannot be combined with --json or --format");
                }
                json = true;
                json_compact = true;
            }
            "--explain" if command == "check" => {
                if diagnostic_explain.is_some() {
                    bail!("--explain may be specified only once");
                }
                diagnostic_explain = Some(take_option_value(
                    arguments,
                    &mut index,
                    "--explain",
                    "a diagnostic code",
                )?);
            }
            "--deny-warnings" if command == "check" => {
                if deny_warnings {
                    bail!("--deny-warnings may be specified only once");
                }
                deny_warnings = true;
            }
            "--resolve" if command == "check" => {
                if resolve {
                    bail!("--resolve may be specified only once");
                }
                resolve = true;
            }
            "--fix" if command == "check" => {
                if fix {
                    bail!("--fix may be specified only once");
                }
                fix = true;
            }
            "--fix=effects" if command == "check" => {
                if fix {
                    bail!("--fix may be specified only once");
                }
                fix = true;
            }
            value if command == "check" && value.starts_with("--fix=") => {
                let mode = &value["--fix=".len()..];
                bail!("--fix accepts no value or `=effects`, not {mode:?}");
            }
            "--dry-run" if command == "check" => {
                if fix_dry_run {
                    bail!("--dry-run may be specified only once");
                }
                fix_dry_run = true;
            }
            "--only" if command == "check" => {
                let codes = take_option_value(arguments, &mut index, "--only", "CODE[,CODE...]")?;
                parse_only_codes(&codes, &mut fix_only)?;
            }
            value if command == "check" && value.starts_with("--only=") => {
                let codes = &value["--only=".len()..];
                parse_only_codes(codes, &mut fix_only)?;
            }
            "--explain-version" if command == "explain" || command == "run" => {
                if explain_version.is_some() {
                    bail!("--explain-version may be specified only once");
                }
                let version =
                    take_option_value(arguments, &mut index, "--explain-version", "1 or 2")?;
                explain_version = Some(match version.as_str() {
                    "1" => 1,
                    "2" => 2,
                    _ => bail!("--explain-version accepts 1 or 2"),
                });
            }
            "--policy-header" if command == "explain" => {
                if policy_header {
                    bail!("--policy-header may be specified only once");
                }
                policy_header = true;
            }
            "--single-instance" if command == "run" => {
                if single_instance.is_some() {
                    bail!("--single-instance may be specified only once");
                }
                single_instance = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--single-instance",
                    "a lock file path",
                )?));
            }
            "--what-if" if command == "run" => {
                if what_if {
                    bail!("--what-if may be specified only once");
                }
                what_if = true;
            }
            "--confirm" if command == "run" => {
                if confirm.is_some() {
                    bail!("--confirm may be specified only once");
                }
                confirm = Some(take_option_value(
                    arguments,
                    &mut index,
                    "--confirm",
                    "a plan fingerprint",
                )?);
            }
            "--confirm-report" if command == "run" => {
                if confirm_report.is_some() {
                    bail!("--confirm-report may be specified only once");
                }
                confirm_report = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--confirm-report",
                    "a what-if report file",
                )?));
            }
            "--model-budget" if matches!(command, "run" | "resume") => {
                if model_budget.is_some() {
                    bail!("--model-budget may be specified only once");
                }
                model_budget = Some(take_option_value(
                    arguments,
                    &mut index,
                    "--model-budget",
                    "a budget such as calls=50,tokens=200000,seconds=120",
                )?);
            }
            option @ ("--model-fixtures" | "--fixture-dir")
                if matches!(command, "run" | "resume") =>
            {
                if let Some(previous) = model_fixtures_flag {
                    if previous == option {
                        bail!("{option} may be specified only once");
                    }
                    bail!("--model-fixtures and --fixture-dir cannot be combined");
                }
                model_fixtures_flag = Some(option);
                model_fixtures = Some(take_option_value(
                    arguments,
                    &mut index,
                    option,
                    "a directory",
                )?);
            }
            "--allow" if command == "explain" => {
                #[cfg(feature = "agent-advisory")]
                {
                    let category =
                        take_option_value(arguments, &mut index, "--allow", "a category")?;
                    allow.push(flow::agent::gate::parse_category(&category)?.to_owned());
                }
                #[cfg(not(feature = "agent-advisory"))]
                bail!("explain --json effect gates require the agent-advisory feature; rebuild with --features agent-advisory");
            }
            "--format" if command == "check" => {
                let format = take_option_value(arguments, &mut index, "--format", "github|json")?;
                match &*format {
                    "github" => github = true,
                    "json" => {}
                    other => bail!("--format accepts github or json, not {other:?}"),
                }
                json = true;
            }
            "--input" => {
                let pair = take_option_value(arguments, &mut index, "--input", "NAME=VALUE")?;
                let (name, value) = pair
                    .split_once('=')
                    .context("--input requires NAME=VALUE")?;
                input_pairs.push((name.to_owned(), value.to_owned()));
                inputs
                    .entry(name.to_owned())
                    .or_insert_with(|| value.to_owned());
            }
            "--answers" => {
                let path = take_option_value(arguments, &mut index, "--answers", "FILE")?;
                if answers.replace(PathBuf::from(path)).is_some() {
                    bail!("--answers may be specified only once");
                }
            }
            "--help" | "-h" => {
                print_help()?;
                return Ok(None);
            }
            "--version" | "-V" => {
                writeln!(io::stdout(), "execute {}", env!("CARGO_PKG_VERSION"))?;
                return Ok(None);
            }
            "--manifest-dir" => {
                if manifest_dir.is_some() {
                    bail!("--manifest-dir may be specified only once");
                }
                if manifest_catalog.is_some() {
                    bail!("--manifest-dir and --manifest-catalog are mutually exclusive");
                }
                manifest_dir = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--manifest-dir",
                    "a directory",
                )?));
            }
            "--manifest-catalog" => {
                if manifest_catalog.is_some() {
                    bail!("--manifest-catalog may be specified only once");
                }
                if manifest_dir.is_some() {
                    bail!("--manifest-dir and --manifest-catalog are mutually exclusive");
                }
                manifest_catalog = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--manifest-catalog",
                    "a packed manifest catalog file",
                )?));
            }
            "--execution-mode" => {
                if execution_mode.is_some() {
                    bail!("--execution-mode may be specified only once");
                }
                let value = take_option_value(
                    arguments,
                    &mut index,
                    "--execution-mode",
                    "trusted or untrusted",
                )?;
                execution_mode = Some(match value.as_str() {
                    "trusted" => flow::capabilities::ExecutionMode::Trusted,
                    "untrusted" => flow::capabilities::ExecutionMode::Untrusted,
                    _ => bail!("--execution-mode must be trusted or untrusted"),
                });
            }
            "--capability-policy"
                if matches!(command, "check" | "explain" | "inspect" | "run" | "resume") =>
            {
                if capability_policy.is_some() {
                    bail!("--capability-policy may be specified only once");
                }
                capability_policy = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--capability-policy",
                    "a policy file",
                )?));
            }
            "--data-flow-policy"
                if matches!(command, "check" | "explain" | "inspect" | "run" | "resume") =>
            {
                if data_flow_policy.is_some() {
                    bail!("--data-flow-policy may be specified only once");
                }
                data_flow_policy = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--data-flow-policy",
                    "a policy file",
                )?));
            }
            "--record" if command == "run" => {
                if record_dir.is_some() {
                    bail!("--record may be specified only once");
                }
                record_dir = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--record",
                    "a new or empty directory",
                )?));
            }
            "--cache-dir" if matches!(command, "run" | "resume") => {
                if cache_dir.is_some() {
                    bail!("--cache-dir may be specified only once");
                }
                cache_dir = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--cache-dir",
                    "a directory",
                )?));
            }
            "--checkpoint" if matches!(command, "run" | "resume") => {
                if checkpoint_dir.is_some() {
                    bail!("--checkpoint may be specified only once");
                }
                checkpoint_dir = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--checkpoint",
                    "a directory",
                )?));
            }
            "--from-record" if command == "resume" => {
                if from_record_dir.is_some() {
                    bail!("--from-record may be specified only once");
                }
                from_record_dir = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--from-record",
                    "a record directory",
                )?));
            }
            "--retry-uncertain" if command == "resume" => {
                if retry_uncertain {
                    bail!("--retry-uncertain may be specified only once");
                }
                retry_uncertain = true;
            }
            "--now" if matches!(command, "run" | "resume") => {
                if now.is_some() {
                    bail!("--now may be specified only once");
                }
                let value =
                    take_option_value(arguments, &mut index, "--now", "a Unix epoch second")?;
                now = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| anyhow!("--now must be a Unix epoch second"))?,
                );
            }
            "--once" if command == "run" => {
                if once {
                    bail!("--once may be specified only once");
                }
                once = true;
            }
            "--headless" if command == "run" => {
                if headless {
                    bail!("--headless may be specified only once");
                }
                headless = true;
            }
            "--trace" if matches!(command, "run" | "resume") => {
                if trace {
                    bail!("--trace may be specified only once");
                }
                trace = true;
            }
            "--max-output-bytes" if matches!(command, "run" | "resume") => {
                if max_output_seen {
                    bail!("--max-output-bytes may be specified only once");
                }
                let value = take_option_value(
                    arguments,
                    &mut index,
                    "--max-output-bytes",
                    "a non-negative integer",
                )?;
                max_output_bytes = value
                    .parse::<usize>()
                    .map_err(|_| anyhow!("--max-output-bytes must be a non-negative integer"))?;
                max_output_seen = true;
            }
            "--max-loop-iterations" if matches!(command, "run" | "resume") => {
                if max_loop_seen {
                    bail!("--max-loop-iterations may be specified only once");
                }
                max_loop_iterations =
                    parse_positive_usize(arguments, &mut index, "--max-loop-iterations")?;
                max_loop_seen = true;
            }
            "--command-timeout-ms" if matches!(command, "run" | "resume") => {
                if command_timeout.is_some() {
                    bail!("--command-timeout-ms may be specified only once");
                }
                let value = parse_positive_usize(arguments, &mut index, "--command-timeout-ms")?;
                let duration = std::time::Duration::from_millis(u64::try_from(value)?);
                std::time::Instant::now()
                    .checked_add(duration)
                    .context("command timeout is too large")?;
                command_timeout = Some(duration);
            }
            "--fs-timeout-ms" if matches!(command, "run" | "resume") => {
                if fs_timeout.is_some() {
                    bail!("--fs-timeout-ms may be specified only once");
                }
                let value = parse_positive_usize(arguments, &mut index, "--fs-timeout-ms")?;
                let duration = std::time::Duration::from_millis(u64::try_from(value)?);
                std::time::Instant::now()
                    .checked_add(duration)
                    .context("filesystem timeout is too large")?;
                fs_timeout = Some(duration);
            }
            "--drain-timeout-ms" if command == "run" => {
                if drain_timeout.is_some() {
                    bail!("--drain-timeout-ms may be specified only once");
                }
                let value = parse_positive_usize(arguments, &mut index, "--drain-timeout-ms")?;
                drain_timeout = Some(std::time::Duration::from_millis(u64::try_from(value)?));
            }
            "--total-timeout-ms" if matches!(command, "run" | "resume") => {
                if total_timeout.is_some() {
                    bail!("--total-timeout-ms may be specified only once");
                }
                let value = take_option_value(
                    arguments,
                    &mut index,
                    "--total-timeout-ms",
                    "a positive integer",
                )?;
                let millis = value
                    .parse::<u64>()
                    .map_err(|_| anyhow!("--total-timeout-ms must be a positive integer"))?;
                if millis == 0 {
                    bail!("--total-timeout-ms must be greater than zero");
                }
                let duration = std::time::Duration::from_millis(millis);
                std::time::Instant::now()
                    .checked_add(duration)
                    .context("total timeout is too large")?;
                total_timeout = Some(duration);
            }
            "--kill-grace-ms" if matches!(command, "run" | "resume") => {
                if kill_grace.is_some() {
                    bail!("--kill-grace-ms may be specified only once");
                }
                let value = take_option_value(
                    arguments,
                    &mut index,
                    "--kill-grace-ms",
                    "a non-negative integer",
                )?;
                let millis = value
                    .parse::<u64>()
                    .map_err(|_| anyhow!("--kill-grace-ms must be a non-negative integer"))?;
                let duration = std::time::Duration::from_millis(millis);
                std::time::Instant::now()
                    .checked_add(duration)
                    .context("kill grace is too large")?;
                kill_grace = Some(duration);
            }
            "--max-runs" if matches!(command, "run" | "resume") => {
                if max_runs.is_some() {
                    bail!("--max-runs may be specified only once");
                }
                max_runs = Some(parse_positive_usize(arguments, &mut index, "--max-runs")?);
            }
            "--missed-ticks" if matches!(command, "run" | "resume") => {
                if missed_ticks.is_some() {
                    bail!("--missed-ticks may be specified only once");
                }
                missed_ticks = Some(take_option_value(
                    arguments,
                    &mut index,
                    "--missed-ticks",
                    "skip, coalesce, or catch-up",
                )?);
            }
            "--max-catch-up" if matches!(command, "run" | "resume") => {
                if max_catch_up.is_some() {
                    bail!("--max-catch-up may be specified only once");
                }
                let value = parse_positive_usize(arguments, &mut index, "--max-catch-up")?;
                if value > 64 {
                    bail!("--max-catch-up must be between 1 and 64");
                }
                max_catch_up = Some(value);
            }
            "--calendar-dedup" if matches!(command, "run" | "resume") => {
                if calendar_dedup.is_some() {
                    bail!("--calendar-dedup may be specified only once");
                }
                calendar_dedup = Some(take_option_value(
                    arguments,
                    &mut index,
                    "--calendar-dedup",
                    "instant or local",
                )?);
            }
            "--schedule-state" if matches!(command, "run" | "resume") => {
                if schedule_state.is_some() {
                    bail!("--schedule-state may be specified only once");
                }
                schedule_state = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--schedule-state",
                    "a state file path",
                )?));
            }
            "--max-record-bytes" if matches!(command, "run" | "resume") => {
                if max_record_bytes_seen {
                    bail!("--max-record-bytes may be specified only once");
                }
                max_record_bytes =
                    parse_positive_usize(arguments, &mut index, "--max-record-bytes")?;
                max_record_bytes_seen = true;
            }
            "--control" if command == "run" => {
                if control {
                    bail!("--control may be specified only once");
                }
                control = true;
            }
            // Taken before parsing: see daemon_forward.
            "--daemon" if command == "run" => {}
            "--break-at" if command == "run" => {
                let line = parse_positive_usize(arguments, &mut index, "--break-at")?;
                break_at.push(line);
            }
            "--agent-policy" if command == "run" => {
                if agent_policy.is_some() {
                    bail!("--agent-policy may be specified only once");
                }
                agent_policy = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--agent-policy",
                    "a policy file",
                )?));
            }
            "--allow-unauthenticated" if command == "run" => {
                if allow_unauthenticated {
                    bail!("--allow-unauthenticated may be specified only once");
                }
                allow_unauthenticated = true;
            }
            "--events" if matches!(command, "run" | "resume") => {
                if events.is_some() {
                    bail!("--events may be specified only once");
                }
                let value =
                    take_option_value(arguments, &mut index, "--events", "document or jsonl")?;
                match value.as_str() {
                    "document" | "jsonl" => events = Some(value),
                    _ => bail!("--events accepts document or jsonl"),
                }
            }
            "--stdin" | "-" if command == "check" => {
                if stdin {
                    bail!("--stdin may be specified only once");
                }
                stdin = true;
            }
            "--path" if command == "check" => {
                if stdin_path.is_some() {
                    bail!("--path may be specified only once");
                }
                stdin_path = Some(PathBuf::from(take_option_value(
                    arguments,
                    &mut index,
                    "--path",
                    "a file name",
                )?));
            }
            value if value.starts_with('-') => bail!("unknown or unsupported option `{value}`"),
            _ => {
                let path = workflow_path(argument)?;
                if command == "check" && file.is_some() {
                    extra_files.push(path);
                } else if file.replace(path).is_some() {
                    bail!("only one workflow file may be specified");
                }
            }
        }
        index += 1;
    }

    if diagnostic_explain.is_some() && (arguments.len() != 3 || file.is_some() || json) {
        bail!("check --explain CODE accepts only a diagnostic code");
    }
    if stdin_path.is_some() && !stdin {
        bail!("--path requires --stdin or -");
    }
    if stdin && (file.is_some() || !extra_files.is_empty()) {
        bail!("--stdin cannot be combined with a workflow file");
    }
    let file = if stdin {
        stdin_path.unwrap_or_else(|| PathBuf::from("<stdin>"))
    } else {
        match (file, diagnostic_explain.is_some()) {
            (Some(file), _) => file,
            (None, true) => PathBuf::new(),
            (None, false) => return Err(anyhow!("missing workflow file\n{}", usage())),
        }
    };
    if fix_dry_run && !fix {
        bail!("--dry-run requires --fix or --fix=effects");
    }
    if !fix_only.is_empty() && !fix {
        bail!("--only requires --fix or --fix=effects");
    }
    if fix && (stdin || file.to_str() == Some("/dev/stdin")) {
        bail!(
            "--fix writes the program file back, so it cannot read the program from standard input"
        );
    }
    if manifest_dir.is_none() && manifest_catalog.is_none() && !stdin && file.is_file() {
        // A program may name its own module catalog in a leading `# execute-modules:`
        // header. An explicit --manifest-dir or --manifest-catalog still wins.
        if let Ok(source) = std::fs::read_to_string(&file) {
            if let Some(relative) = flow::manifest::execute_modules_header(&source)? {
                let program_dir = match file.parent() {
                    Some(dir) if !dir.as_os_str().is_empty() => dir,
                    _ => Path::new("."),
                };
                manifest_dir = Some(flow::manifest::resolve_execute_modules_dir(
                    program_dir,
                    &relative,
                )?);
            }
        }
    }
    if json_compact && github {
        bail!("--json=compact cannot be combined with --format github");
    }
    if command == "resume" && checkpoint_dir.is_none() && from_record_dir.is_none() {
        bail!("resume requires --checkpoint DIR or --from-record DIR");
    }
    if checkpoint_dir.is_some() && from_record_dir.is_some() {
        bail!("--from-record cannot be combined with --checkpoint");
    }
    if !break_at.is_empty() && !control {
        bail!("--break-at requires --control");
    }
    if agent_policy.is_some() && !control {
        bail!("--agent-policy requires --control");
    }
    if allow_unauthenticated && !control {
        bail!("--allow-unauthenticated requires --control");
    }
    if agent_policy.is_some() && allow_unauthenticated {
        bail!("--allow-unauthenticated and --agent-policy are mutually exclusive");
    }
    if explain_version.is_some()
        && !(command == "explain" && json || command == "run" && (what_if || confirm.is_some()))
    {
        bail!("--explain-version requires explain --json, run --what-if, or run --confirm");
    }
    if confirm_report.is_some() && confirm.is_none() {
        bail!("--confirm-report requires --confirm");
    }
    Ok(Some(Args {
        inputs,
        input_pairs,
        answers,
        program_arguments,
        program_arguments_literal,
        json,
        json_compact,
        diagnostic_explain,
        deny_warnings,
        fix,
        stdin,
        stdin_source: None,
        resolve,
        explain_version,
        allow,
        what_if,
        confirm,
        confirm_report,
        model_fixtures,
        model_budget,
        policy_header,
        single_instance,
        github,
        command,
        file,
        extra_files,
        manifest_dir,
        manifest_catalog,
        capability_policy,
        execution_mode,
        data_flow_policy,
        cache_dir,
        checkpoint_dir,
        from_record_dir,
        retry_uncertain,
        now,
        once,
        trace,
        headless,
        max_output_bytes,
        max_loop_iterations,
        max_runs,
        missed_ticks,
        max_catch_up,
        calendar_dedup,
        schedule_state,
        command_timeout,
        fs_timeout,
        drain_timeout,
        total_timeout,
        kill_grace,
        max_record_bytes,
        max_record_bytes_set: max_record_bytes_seen,
        record_dir,
        control,
        break_at,
        agent_policy,
        allow_unauthenticated,
        events,
    }))
}

/// Convert a local file URI without changing ordinary path interpretation.
/// Percent escapes decode to Unix filename bytes, not form-encoded text.
pub(crate) fn workflow_path(argument: &str) -> Result<PathBuf> {
    if !argument
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return Ok(PathBuf::from(argument));
    }
    let rest = &argument[5..];
    let path = if let Some(authority_path) = rest.strip_prefix("//") {
        let (authority, path) = authority_path
            .split_once('/')
            .context("file URI requires an absolute path")?;
        if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
            bail!(
                "file URI must refer to this computer; remote host {authority:?} is not supported"
            );
        }
        format!("/{path}")
    } else {
        rest.to_owned()
    };
    if !path.starts_with('/') {
        bail!("file URI requires an absolute path");
    }
    if path.contains(['?', '#']) {
        bail!(
            "file URI queries and fragments are not supported; encode filename characters as %3F and %23"
        );
    }
    let mut decoded = Vec::with_capacity(path.len());
    let bytes = path.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let value = if bytes[index] == b'%' {
            let high = bytes.get(index + 1).and_then(|v| (*v as char).to_digit(16));
            let low = bytes.get(index + 2).and_then(|v| (*v as char).to_digit(16));
            match (high, low) {
                (Some(high), Some(low)) => {
                    index += 3;
                    (high * 16 + low) as u8
                }
                _ => bail!("invalid percent escape in file URI"),
            }
        } else {
            let value = bytes[index];
            index += 1;
            value
        };
        if value == 0 {
            bail!("file URI cannot contain a NUL filename byte");
        }
        decoded.push(value);
    }
    #[cfg(unix)]
    return Ok(PathBuf::from(std::ffi::OsString::from_vec(decoded)));
    #[cfg(windows)]
    {
        let path = String::from_utf8(decoded).context("Windows file URI must contain UTF-8")?;
        let path = path
            .strip_prefix('/')
            .filter(|p| p.as_bytes().get(1) == Some(&b':'))
            .unwrap_or(&path);
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            bail!("Windows file URI requires an absolute drive path");
        }
        Ok(path)
    }
}

fn parse_positive_usize(arguments: &[String], index: &mut usize, option: &str) -> Result<usize> {
    let value = take_option_value(arguments, index, option, "a positive integer")?;
    let parsed = value
        .parse::<usize>()
        .map_err(|_| anyhow!("{option} must be a positive integer"))?;
    if parsed == 0 {
        bail!("{option} must be greater than zero");
    }
    Ok(parsed)
}

fn parse_only_codes(raw: &str, out: &mut BTreeSet<String>) -> Result<()> {
    if raw.is_empty() {
        bail!("--only requires at least one diagnostic code");
    }
    for part in raw.split(',') {
        let code = part.trim();
        if code.is_empty() {
            bail!("--only contains an empty diagnostic code");
        }
        if code.starts_with('-') {
            bail!("--only requires diagnostic codes, got `{code}`");
        }
        out.insert(code.to_owned());
    }
    Ok(())
}

pub(crate) fn take_option_value(
    arguments: &[String],
    index: &mut usize,
    option: &str,
    expected: &str,
) -> Result<String> {
    *index += 1;
    let value = arguments
        .get(*index)
        .ok_or_else(|| anyhow!("{option} requires {expected}"))?;
    if value.starts_with('-') {
        bail!("{option} requires {expected}, got `{value}`");
    }
    Ok(value.clone())
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    #[test]
    fn parser_accepts_borrowed_arguments_and_preserves_literal_boundary() {
        let arguments = vec![
            "run".to_owned(),
            "workflow.program".to_owned(),
            "--".to_owned(),
            "--help".to_owned(),
        ];
        let parsed = parse_args(&arguments)
            .expect("arguments parse")
            .expect("run arguments");
        assert!(parsed.program_arguments_literal);
        assert_eq!(parsed.program_arguments, ["--help"]);
    }

    #[test]
    fn check_explain_parses_without_a_workflow_file() {
        let arguments = vec![
            "check".to_owned(),
            "--explain".to_owned(),
            "check.scope".to_owned(),
        ];
        let parsed = parse_args(&arguments)
            .expect("arguments parse")
            .expect("check explain arguments");
        assert_eq!(parsed.diagnostic_explain.as_deref(), Some("check.scope"));
        assert!(parsed.file.as_os_str().is_empty());
    }

    #[test]
    fn check_explain_rejects_a_workflow_file_and_json_mode() {
        for tail in [
            vec!["check.scope", "workflow.program"],
            vec!["check.scope", "--json"],
        ] {
            let arguments = std::iter::once("check".to_owned())
                .chain(std::iter::once("--explain".to_owned()))
                .chain(tail.into_iter().map(str::to_owned))
                .collect::<Vec<_>>();
            assert!(parse_args(&arguments).is_err());
        }
    }

    #[test]
    fn program_header_supplies_its_module_catalog_without_a_flag() {
        let base = tempfile::tempdir().expect("temp dir");
        let catalog = base.path().join("catalog");
        std::fs::create_dir_all(&catalog).expect("catalog dir");
        let program = base.path().join("caller.program");
        std::fs::write(
            &program,
            "# execute-modules: ./catalog\naccept payload as json\n",
        )
        .expect("program");
        let arguments = vec!["check".to_owned(), program.display().to_string()];
        let parsed = parse_args(&arguments)
            .expect("arguments parse")
            .expect("check arguments");
        let resolved = parsed.manifest_dir.expect("header catalog");
        assert_eq!(
            resolved,
            std::fs::canonicalize(&catalog).expect("canonical catalog")
        );
    }

    #[test]
    fn program_header_pointing_outside_the_tree_is_refused() {
        let base = tempfile::tempdir().expect("temp dir");
        let tree = base.path().join("tree");
        std::fs::create_dir_all(&tree).expect("tree dir");
        std::fs::create_dir_all(base.path().join("outside")).expect("outside dir");
        let program = tree.join("caller.program");
        std::fs::write(
            &program,
            "# execute-modules: ../outside\naccept payload as json\n",
        )
        .expect("program");
        let arguments = vec!["check".to_owned(), program.display().to_string()];
        assert!(parse_args(&arguments).is_err());
    }

    #[test]
    fn explicit_manifest_dir_overrides_the_program_header() {
        let base = tempfile::tempdir().expect("temp dir");
        let program = base.path().join("caller.program");
        std::fs::write(
            &program,
            "# execute-modules: ./missing\naccept payload as json\n",
        )
        .expect("program");
        let arguments = vec![
            "check".to_owned(),
            "--manifest-dir".to_owned(),
            base.path().display().to_string(),
            program.display().to_string(),
        ];
        let parsed = parse_args(&arguments)
            .expect("arguments parse")
            .expect("check arguments");
        assert_eq!(parsed.manifest_dir.as_deref(), Some(base.path()));
    }

    #[test]
    fn schedule_state_option_is_recorded_for_run() {
        let arguments = vec![
            "run".to_owned(),
            "workflow.program".to_owned(),
            "--schedule-state".to_owned(),
            "state.json".to_owned(),
        ];
        let parsed = parse_args(&arguments)
            .expect("arguments parse")
            .expect("run arguments");
        assert_eq!(
            parsed.schedule_state.as_deref(),
            Some(std::path::Path::new("state.json"))
        );
    }

    #[test]
    fn schedule_state_option_needs_a_path_and_is_not_a_check_option() {
        let missing = vec![
            "run".to_owned(),
            "workflow.program".to_owned(),
            "--schedule-state".to_owned(),
        ];
        assert!(parse_args(&missing).is_err());
        let check = vec![
            "check".to_owned(),
            "workflow.program".to_owned(),
            "--schedule-state".to_owned(),
            "state.json".to_owned(),
        ];
        assert!(parse_args(&check).is_err());
    }

    #[test]
    fn check_fix_effects_dry_run_and_only_options_parse_and_validate() {
        let valid = vec![
            "check".to_owned(),
            "workflow.program".to_owned(),
            "--fix=effects".to_owned(),
            "--dry-run".to_owned(),
            "--only".to_owned(),
            "check.undefined_name,applet.unknown".to_owned(),
            "--only=parse.syntax".to_owned(),
        ];
        let parsed = parse_args(&valid)
            .expect("fix options parse")
            .expect("check args");
        assert!(parsed.fix);

        for invalid in [
            vec!["check", "w.program", "--dry-run"],
            vec!["check", "w.program", "--only", "check.undefined_name"],
            vec!["check", "w.program", "--fix=bogus"],
            vec!["check", "w.program", "--fix", "--fix=effects"],
            vec!["check", "w.program", "--fix", "--only", ""],
            vec!["check", "w.program", "--fix", "--only", "a,,b"],
            vec!["check", "w.program", "--fix", "--dry-run", "--dry-run"],
            vec!["check", "--stdin", "--fix=effects"],
            vec!["run", "w.program", "--fix=effects"],
            vec!["run", "w.program", "--dry-run"],
        ] {
            let args: Vec<String> = invalid.into_iter().map(str::to_owned).collect();
            assert!(parse_args(&args).is_err(), "expected error for {args:?}");
        }
    }
}
