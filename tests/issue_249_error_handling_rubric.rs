use anyhow::Result;
use flow::ast::Value;
use flow::runtime::execution_result::{
    error_chain_messages, error_envelope, error_value, format_error_chain, ErrorCategory,
    ExecutionFailure, ExecutionKind, ExecutionResult, StageResult,
};
use flow::runtime::RunOptions;
use std::collections::BTreeMap;
use std::time::Duration;

/// Materialize bundled manifests into an isolated directory so tests never
/// depend on local `manifests/` ACLs or optional `test-fixtures` binaries.
fn bundled_registry(manifest_root: &std::path::Path) -> Result<flow::manifest::Registry> {
    let index = flow::bundled_manifests::index()?;
    for (position, entry) in index.entries().iter().enumerate() {
        std::fs::write(manifest_root.join(entry.file()), index.body(position)?)?;
    }
    flow::manifest::Registry::from_bundled(manifest_root)
}

fn run_program(source: &str, cwd: &std::path::Path) -> Result<flow::runtime::RunResult> {
    let program = flow::parser::parse(source)?;
    let manifest_root = tempfile::tempdir()?;
    let registry = bundled_registry(manifest_root.path())?;
    flow::runtime::validate(&program, &registry).map_err(|error| anyhow::anyhow!("{error:#}"))?;
    let options = RunOptions {
        command_timeout: Some(Duration::from_secs(15)),
        ..RunOptions::new(cwd.to_path_buf())
    };
    flow::runtime::run(&program, &registry, &options)
}

fn record_fields(value: Value) -> BTreeMap<String, Value> {
    let Value::Record(fields) = value else {
        panic!("expected record value, got {value:?}");
    };
    fields
}

#[test]
fn try_catch_finally_captures_structured_failure_and_runs_cleanup() -> Result<()> {
    let work = tempfile::tempdir()?;
    let caught_path = work.path().join("caught.json");
    let caught_literal = serde_json::to_string(&caught_path.display().to_string())?;
    let source = format!(
        "try\n  run number.parse_integer with text \"not-a-number\"\ncatch problem\n  then encode problem as json\n  then save to {caught_literal}\nfinally\n  use value \"cleanup-ran\"\n"
    );

    let result = run_program(&source, work.path())?;
    assert_eq!(result.output, b"cleanup-ran");

    let caught_bytes = std::fs::read(&caught_path)?;
    let caught: serde_json::Value = serde_json::from_slice(&caught_bytes)?;
    assert_eq!(caught["kind"], "failure", "{caught}");
    assert!(caught["message"].is_string(), "{caught}");
    assert!(caught["effect_certainty"].is_string(), "{caught}");
    assert!(caught["stages"].is_array(), "{caught}");
    Ok(())
}

#[test]
fn uncaught_applet_failure_propagates_with_structured_envelope() -> Result<()> {
    let work = tempfile::tempdir()?;
    let source = "run number.parse_integer with text \"not-a-number\"\n";

    let error = match run_program(source, work.path()) {
        Ok(_) => anyhow::bail!("invalid integer must fail"),
        Err(error) => error,
    };

    let env = error_envelope(&error);
    assert_eq!(env.kind, ExecutionKind::Failure);
    assert_eq!(env.category, ErrorCategory::Execution);
    assert!(!env.code.is_empty(), "{env:?}");
    assert!(!env.message.is_empty(), "{env:?}");
    assert!(!env.chain.is_empty(), "{env:?}");
    assert_eq!(env.formatted_chain(), format_error_chain(&error));

    let env_fields = record_fields(env.to_value());
    assert_eq!(
        env_fields.get("category"),
        Some(&Value::String("execution".into()))
    );
    assert_eq!(
        env_fields.get("kind"),
        Some(&Value::String("failure".into()))
    );
    assert_eq!(
        env_fields.get("retryable"),
        Some(&Value::Bool(env.retryable))
    );
    Ok(())
}

#[test]
fn nested_try_catch_rethrows_and_runs_outer_cleanup() -> Result<()> {
    let work = tempfile::tempdir()?;
    let marker_path = work.path().join("outer.json");
    let marker_literal = serde_json::to_string(&marker_path.display().to_string())?;
    let source = format!(
        "try\n  try\n    run number.parse_integer with text \"inner-bad\"\n  catch inner\n    run number.parse_integer with text \"catch-bad\"\ncatch outer\n  then encode outer as json\n  then save to {marker_literal}\nfinally\n  use value \"outer-cleanup\"\n"
    );

    let result = run_program(&source, work.path())?;
    assert_eq!(result.output, b"outer-cleanup");

    let outer: serde_json::Value = serde_json::from_slice(&std::fs::read(&marker_path)?)?;
    assert_eq!(outer["kind"], "failure", "{outer}");
    Ok(())
}

#[test]
fn error_envelope_classifies_io_unknown_and_retryable_results() {
    // Missing file I/O error -> io category, ENOENT code, raw OS number preserved.
    let io_error = anyhow::Error::new(std::io::Error::from_raw_os_error(2)).context("open config");
    let io_env = error_envelope(&io_error);
    assert_eq!(io_env.kind, ExecutionKind::IoError);
    assert_eq!(io_env.category, ErrorCategory::Io);
    assert_eq!(io_env.code, "ENOENT");
    assert_eq!(io_env.errno_name.as_deref(), Some("ENOENT"));
    assert_eq!(io_env.os_error, Some(2));
    assert_eq!(io_env.exit_status, None);
    assert!(!io_env.retryable);
    assert_eq!(io_env.chain[0], "open config");
    assert!(io_env.chain.len() >= 2, "{io_env:?}");
    assert_eq!(io_env.chain, error_chain_messages(&io_error));

    // Opaque error -> conservative unknown classification without fabricated exit status.
    let opaque = anyhow::anyhow!("opaque failure").context("running phase");
    let opaque_env = error_envelope(&opaque);
    assert_eq!(opaque_env.kind, ExecutionKind::UnknownError);
    assert_eq!(opaque_env.category, ErrorCategory::Unknown);
    assert_eq!(opaque_env.code, "unknown_error");
    assert_eq!(opaque_env.exit_status, None);
    assert_eq!(opaque_env.step_line, None);
    assert!(!opaque_env.retryable);
    assert_eq!(
        opaque_env.formatted_chain(),
        "running phase: opaque failure"
    );

    // Retryable failure before any effect started -> retryable=true and temp_fail code.
    let outcome = flow::contracts::Outcome {
        status: 75,
        name: "busy".into(),
        kind: flow::contracts::OutcomeKind::Retryable,
        effect_certainty: flow::contracts::EffectCertainty::NotStarted,
    };
    let result = ExecutionResult::from_outcome(
        outcome.clone(),
        Some(Vec::new()),
        None,
        None,
        vec![StageResult::exited(23, "remote.sync", 75, outcome, None)],
    );
    let failure = ExecutionFailure::new(result);
    let retry_env = failure.error_envelope();
    assert_eq!(retry_env.kind, ExecutionKind::Retryable);
    assert_eq!(retry_env.category, ErrorCategory::Transient);
    assert_eq!(retry_env.code, "temp_fail");
    assert!(retry_env.retryable);
    assert_eq!(retry_env.step_line, Some(23));
    assert_eq!(retry_env.exit_status, Some(75));
    assert_eq!(retry_env.outcome.as_deref(), Some("busy"));

    // Uncertain timeout is never marked automatically retryable.
    let uncertain = ExecutionResult::runtime_failure(
        ExecutionKind::Timeout,
        "command timed out",
        flow::contracts::EffectCertainty::Uncertain,
    );
    let uncertain_env = uncertain.error_envelope(Some(9));
    assert_eq!(uncertain_env.kind, ExecutionKind::Timeout);
    assert_eq!(uncertain_env.category, ErrorCategory::Timeout);
    assert_eq!(uncertain_env.code, "timeout");
    assert_eq!(uncertain_env.step_line, Some(9));
    assert_eq!(uncertain_env.exit_status, None);
    assert!(!uncertain_env.retryable);
}

#[cfg(unix)]
#[test]
fn keep_status_and_keep_result_preserve_exit_status_code_and_streams() -> Result<()> {
    let work = tempfile::tempdir()?;
    let source = concat!(
        "run \"sh\" with arguments [\"-c\", \"printf ok; exit 75\"] ",
        "and keep status as exit_code and keep result as exec_record\n",
        "if exit_code is 75\n",
        "  then encode exec_record as json\n",
        "otherwise\n",
        "  fail with message \"unexpected exit status\"\n",
    );

    let result = run_program(source, work.path())?;
    let record: serde_json::Value = serde_json::from_slice(&result.output)?;
    assert_eq!(record["status"], 75, "{record}");
    assert_eq!(record["code"], "temp_fail", "{record}");
    assert_eq!(record["stdout_captured"], true, "{record}");
    assert_eq!(record["stdout"], serde_json::json!([111, 107]), "{record}");
    assert_eq!(record["stages"].as_array().map(Vec::len), Some(1));
    Ok(())
}

#[cfg(unix)]
#[test]
fn per_command_timeout_kills_command_and_reports_timeout_envelope() -> Result<()> {
    let work = tempfile::tempdir()?;
    let source = "run \"sh\" with arguments [\"-c\", \"sleep 5\"] and timeout 1 seconds\n";

    let error = match run_program(source, work.path()) {
        Ok(_) => anyhow::bail!("sleeping command must time out"),
        Err(error) => error,
    };

    let caught = record_fields(error_value(&error));
    assert_eq!(caught.get("kind"), Some(&Value::String("timeout".into())));
    assert_eq!(caught.get("status"), Some(&Value::Null));
    assert_eq!(
        caught.get("effect_certainty"),
        Some(&Value::String("uncertain".into()))
    );

    let env = error_envelope(&error);
    assert_eq!(env.kind, ExecutionKind::Timeout);
    assert_eq!(env.category, ErrorCategory::Timeout);
    assert_eq!(env.code, "timeout");
    assert_eq!(env.exit_status, None);
    assert!(!env.retryable);
    assert!(!env.message.is_empty(), "{env:?}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn caught_nonzero_command_exposes_sysexits_code_and_captured_streams() -> Result<()> {
    let work = tempfile::tempdir()?;
    let source = concat!(
        "try\n",
        "  run \"sh\" with arguments [\"-c\", \"printf partial; printf boom >&2; exit 78\"]\n",
        "catch problem\n",
        "  then encode problem as json\n",
    );

    let result = run_program(source, work.path())?;
    let caught: serde_json::Value = serde_json::from_slice(&result.output)?;
    assert_eq!(caught["kind"], "failure", "{caught}");
    assert_eq!(caught["status"], 78, "{caught}");
    assert_eq!(caught["code"], "config", "{caught}");
    assert_eq!(caught["stdout_captured"], true, "{caught}");
    assert_eq!(
        caught["stdout"],
        serde_json::json!(b"partial".to_vec()),
        "{caught}"
    );
    if caught["stderr_captured"] == true {
        assert_eq!(
            caught["stderr"],
            serde_json::json!(b"boom".to_vec()),
            "{caught}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn finally_failure_while_unwinding_retains_primary_command_error() -> Result<()> {
    let work = tempfile::tempdir()?;
    let source = concat!(
        "try\n",
        "  run \"sh\" with arguments [\"-c\", \"printf primary-err >&2; exit 7\"]\n",
        "finally\n",
        "  run \"sh\" with arguments [\"-c\", \"printf cleanup-err >&2; exit 9\"]\n",
    );

    let error = match run_program(source, work.path()) {
        Ok(_) => anyhow::bail!("failing finally must propagate"),
        Err(error) => error,
    };

    let env = error_envelope(&error);
    assert_eq!(env.kind, ExecutionKind::Failure);
    assert_eq!(env.category, ErrorCategory::Execution);
    assert_eq!(env.exit_status, Some(9));
    assert!(
        env.message
            .contains("finally block failed while unwinding earlier error:"),
        "{}",
        env.message
    );
    assert!(
        env.message.contains("primary-err") || env.message.contains("7"),
        "{}",
        env.message
    );
    assert!(
        env.message.contains("cleanup-err") || env.message.contains("9"),
        "{}",
        env.message
    );
    Ok(())
}
