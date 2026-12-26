//! Transient systemd user scope application applets (#353).
//!
//! Provides three in-process applets backed by the pure builders and validators
//! in `crate::runtime::handoff`:
//! - `app.launch`: launch an application inside a transient systemd user scope
//!   via `systemd-run --user` (optionally wrapping `uwsm-app --`).
//! - `app.stop`: stop a transient systemd user unit via `systemctl --user stop`.
//! - `app.list`: list transient systemd user scopes via `systemctl --user list-units`
//!   or parse pre-captured `raw` output.
//!
//! All three applets support deterministic `dry_run: true` without mutating host
//! systemd state. Only `--user` scope and allow-listed unit properties are
//! permitted, so `privileged` is always `false`.

use super::{
    absence, failed, invalid, optional_bool, optional_string, required_string, AppletError,
    ExecutionContext,
};
use crate::runtime::handoff::{
    self, AppLaunchBackend, AppLaunchSpec, AppOutputMode, CommandOutput,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static UNIT_COUNTER: AtomicU64 = AtomicU64::new(1);

fn optional_nullable_string<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn required_string_list(args: &Map<String, Value>, name: &str) -> Result<Vec<String>, AppletError> {
    let Some(values) = args.get(name).and_then(Value::as_array) else {
        return Err(invalid(format!("args.{name} must be a list of strings")));
    };
    if values.is_empty() {
        return Err(invalid(format!("args.{name} must not be empty")));
    }
    let mut out = Vec::with_capacity(values.len());
    for (idx, value) in values.iter().enumerate() {
        let Some(item) = value.as_str() else {
            return Err(invalid(format!("args.{name}[{idx}] must be a string")));
        };
        out.push(item.to_owned());
    }
    Ok(out)
}

fn optional_string_map(
    args: &Map<String, Value>,
    name: &str,
) -> Result<BTreeMap<String, String>, AppletError> {
    let mut out = BTreeMap::new();
    match args.get(name) {
        None | Some(Value::Null) => return Ok(out),
        Some(Value::Object(map)) => {
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return Err(invalid(format!("args.{name}.{key} must be a string")));
                };
                out.insert(key.clone(), text.to_owned());
            }
        }
        Some(_) => return Err(invalid(format!("args.{name} must be a record of strings"))),
    }
    Ok(out)
}

fn uwsm_app_available() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join("uwsm-app");
        let Ok(meta) = std::fs::metadata(&candidate) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

fn run_host_command(argv: &[String]) -> Result<CommandOutput, AppletError> {
    let Some((program, rest)) = argv.split_first() else {
        return Err(invalid("empty command argv"));
    };
    let output = Command::new(program)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                absence("not_found", format!("{program} binary not found"))
            } else {
                failed(
                    "app_command_failed",
                    format!("failed to run {}: {error}", argv.join(" ")),
                )
            }
        })?;
    Ok(CommandOutput {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn failure_detail(argv: &[String], output: &CommandOutput) -> String {
    let detail = if !output.stderr.trim().is_empty() {
        output.stderr.trim()
    } else if !output.stdout.trim().is_empty() {
        output.stdout.trim()
    } else {
        "no output"
    };
    format!(
        "{} exited with status {}: {detail}",
        argv.join(" "),
        output.status
    )
}

fn run_with_runner<F>(argv: &[String], runner: &mut F) -> Result<CommandOutput, AppletError>
where
    F: FnMut(&[String]) -> Result<CommandOutput, AppletError>,
{
    let mut captured: Option<Result<CommandOutput, AppletError>> = None;
    handoff::run_argv_with(argv, |checked| {
        captured = Some(runner(checked));
        Ok(CommandOutput {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    })
    .map_err(|error| invalid(error.to_string()))?;
    captured.unwrap_or_else(|| Err(invalid("runner was not invoked")))
}

fn unique_unit_suffix() -> String {
    let seq = UNIT_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{seq}", std::process::id())
}

fn build_launch_request(
    args: &Map<String, Value>,
    dry_run: bool,
    uwsm_available: bool,
) -> Result<(AppLaunchSpec, &'static str, Vec<String>), AppletError> {
    let command_argv = required_string_list(args, "argv")?;
    let explicit_unit = optional_nullable_string(args, "unit_name")?;
    let description = optional_nullable_string(args, "description")?.map(str::to_owned);
    let slice = optional_string(args, "slice", handoff::DEFAULT_APP_SLICE)?.to_owned();
    let collect = optional_bool(args, "collect", true)?;
    let scope = optional_bool(args, "scope", true)?;
    let output = AppOutputMode::parse(optional_string(args, "output", "null")?)
        .map_err(|error| invalid(error.to_string()))?;
    let backend = AppLaunchBackend::parse(optional_string(args, "backend", "auto")?)
        .map_err(|error| invalid(error.to_string()))?;
    let working_directory = optional_nullable_string(args, "working_directory")?.map(str::to_owned);
    let environment = optional_string_map(args, "environment")?;
    let properties = optional_string_map(args, "properties")?;

    let suffix = if explicit_unit.is_none() && !dry_run {
        Some(unique_unit_suffix())
    } else {
        None
    };
    let unit = handoff::derive_unit_name(explicit_unit, &command_argv[0], suffix.as_deref())
        .map_err(|error| invalid(error.to_string()))?;

    let spec = AppLaunchSpec {
        unit,
        description,
        slice,
        scope,
        quiet: true,
        collect,
        output,
        working_directory,
        environment,
        properties,
        argv: command_argv,
    };

    // During dry_run, `auto` never probes host PATH so output stays deterministic.
    let probe_uwsm = if dry_run { false } else { uwsm_available };
    let (selected_backend, full_argv) = handoff::app_launch_argv(&spec, backend, probe_uwsm)
        .map_err(|error| invalid(error.to_string()))?;

    Ok((spec, selected_backend, full_argv))
}

/// `app.launch`: start an application as a transient systemd user scope.
pub(super) fn launch(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let mut runner = run_host_command;
    launch_with_runner(args, context, uwsm_app_available(), &mut runner)
}

pub(crate) fn launch_with_runner<F>(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
    uwsm_available: bool,
    runner: &mut F,
) -> Result<Value, AppletError>
where
    F: FnMut(&[String]) -> Result<CommandOutput, AppletError>,
{
    context.checkpoint()?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let (spec, selected_backend, full_argv) = build_launch_request(args, dry_run, uwsm_available)?;

    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "unit": spec.unit,
            "slice": spec.slice,
            "backend": selected_backend,
            "scope": spec.scope,
            "collect": spec.collect,
            "output": spec.output.as_str(),
            "privileged": false,
            "dry_run": true,
            "started": false,
            "pid": Value::Null,
            "argv": full_argv,
        }));
    }

    let output = run_with_runner(&full_argv, runner)?;
    context.checkpoint()?;
    if output.status != 0 {
        return Err(failed(
            "systemd_run_failed",
            failure_detail(&full_argv, &output),
        ));
    }

    let show_argv = handoff::systemctl_show_main_pid_argv(&spec.unit)
        .map_err(|error| invalid(error.to_string()))?;
    let pid = run_with_runner(&show_argv, runner)
        .ok()
        .filter(|res| res.status == 0)
        .and_then(|res| handoff::parse_main_pid(&res.stdout));

    Ok(json!({
        "outcome": "ok",
        "unit": spec.unit,
        "slice": spec.slice,
        "backend": selected_backend,
        "scope": spec.scope,
        "collect": spec.collect,
        "output": spec.output.as_str(),
        "privileged": false,
        "dry_run": false,
        "started": true,
        "pid": pid,
        "argv": full_argv,
    }))
}

/// `app.stop`: stop a transient systemd user unit via `systemctl --user stop`.
pub(super) fn stop(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let mut runner = run_host_command;
    stop_with_runner(args, context, &mut runner)
}

pub(crate) fn stop_with_runner<F>(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
    runner: &mut F,
) -> Result<Value, AppletError>
where
    F: FnMut(&[String]) -> Result<CommandOutput, AppletError>,
{
    context.checkpoint()?;
    let unit = required_string(args, "unit")?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let argv =
        handoff::systemctl_stop_user_argv(unit).map_err(|error| invalid(error.to_string()))?;

    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "unit": unit,
            "scope": "user",
            "privileged": false,
            "dry_run": true,
            "stopped": false,
            "argv": argv,
        }));
    }

    let output = run_with_runner(&argv, runner)?;
    context.checkpoint()?;
    if output.status != 0 {
        return Err(failed("systemctl_failed", failure_detail(&argv, &output)));
    }

    Ok(json!({
        "outcome": "ok",
        "unit": unit,
        "scope": "user",
        "privileged": false,
        "dry_run": false,
        "stopped": true,
        "argv": argv,
    }))
}

/// `app.list`: list transient systemd user scopes via `systemctl --user list-units`
/// or parse a pre-captured `raw` fixture.
pub(super) fn list(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let mut runner = run_host_command;
    list_with_runner(args, context, &mut runner)
}

pub(crate) fn list_with_runner<F>(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
    runner: &mut F,
) -> Result<Value, AppletError>
where
    F: FnMut(&[String]) -> Result<CommandOutput, AppletError>,
{
    context.checkpoint()?;
    let pattern = optional_string(args, "pattern", handoff::DEFAULT_APP_LIST_PATTERN)?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let raw = optional_nullable_string(args, "raw")?;
    let argv = handoff::systemctl_list_user_scopes_argv(Some(pattern))
        .map_err(|error| invalid(error.to_string()))?;

    let to_json_units = |text: &str| -> Vec<Value> {
        handoff::parse_list_units_output(text)
            .into_iter()
            .map(|entry| {
                json!({
                    "unit": entry.unit,
                    "load": entry.load,
                    "active": entry.active,
                    "sub": entry.sub,
                    "description": entry.description,
                })
            })
            .collect()
    };

    if let Some(fixture) = raw {
        let units = to_json_units(fixture);
        return Ok(json!({
            "outcome": "ok",
            "scope": "user",
            "pattern": pattern,
            "privileged": false,
            "dry_run": dry_run,
            "count": units.len(),
            "units": units,
            "argv": argv,
        }));
    }

    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "scope": "user",
            "pattern": pattern,
            "privileged": false,
            "dry_run": true,
            "count": 0,
            "units": [],
            "argv": argv,
        }));
    }

    let output = run_with_runner(&argv, runner)?;
    context.checkpoint()?;
    if output.status != 0 {
        return Err(failed("systemctl_failed", failure_detail(&argv, &output)));
    }

    let units = to_json_units(&output.stdout);
    Ok(json!({
        "outcome": "ok",
        "scope": "user",
        "pattern": pattern,
        "privileged": false,
        "dry_run": false,
        "count": units.len(),
        "units": units,
        "argv": argv,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn launch_stop_and_list_work_with_mocked_runner() {
        let ctx = ExecutionContext::unrestricted();
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut runner = |argv: &[String]| -> Result<CommandOutput, AppletError> {
            calls.push(argv.to_vec());
            if argv.first().map(String::as_str) == Some("systemd-run") {
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            } else if argv.iter().any(|a| a == "show") {
                Ok(CommandOutput {
                    status: 0,
                    stdout: "4321\n".to_owned(),
                    stderr: String::new(),
                })
            } else if argv.iter().any(|a| a == "stop") {
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            } else {
                Ok(CommandOutput {
                    status: 0,
                    stdout: "app-spotify-1.scope loaded active running Spotify\n".to_owned(),
                    stderr: String::new(),
                })
            }
        };

        let launched = launch_with_runner(
            &map(json!({
                "argv": ["spotify"],
                "unit_name": "app-spotify-1",
                "backend": "auto"
            })),
            &ctx,
            true,
            &mut runner,
        )
        .unwrap();
        assert_eq!(launched["outcome"], "ok");
        assert_eq!(launched["backend"], "uwsm");
        assert_eq!(launched["started"], true);
        assert_eq!(launched["pid"], 4321);

        let stopped = stop_with_runner(
            &map(json!({"unit": "app-spotify-1.scope"})),
            &ctx,
            &mut runner,
        )
        .unwrap();
        assert_eq!(stopped["outcome"], "ok");
        assert_eq!(stopped["stopped"], true);

        let listed = list_with_runner(&map(json!({})), &ctx, &mut runner).unwrap();
        assert_eq!(listed["outcome"], "ok");
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["units"][0]["unit"], "app-spotify-1.scope");

        drop(runner);
        assert!(calls[0].iter().any(|a| a == "uwsm-app"));
        assert!(calls[1].iter().any(|a| a == "MainPID"));

        let mut fail_runner = |_: &[String]| -> Result<CommandOutput, AppletError> {
            Ok(CommandOutput {
                status: 1,
                stdout: String::new(),
                stderr: "boom".to_owned(),
            })
        };
        assert_eq!(
            launch_with_runner(
                &map(json!({"argv": ["spotify"], "unit_name": "app-spotify-2"})),
                &ctx,
                false,
                &mut fail_runner
            )
            .unwrap_err()
            .code,
            "systemd_run_failed"
        );
        assert_eq!(
            stop_with_runner(
                &map(json!({"unit": "app-spotify-2.scope"})),
                &ctx,
                &mut fail_runner
            )
            .unwrap_err()
            .code,
            "systemctl_failed"
        );
        assert_eq!(
            list_with_runner(&map(json!({})), &ctx, &mut fail_runner)
                .unwrap_err()
                .code,
            "systemctl_failed"
        );
    }
}
