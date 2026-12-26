//! Issue #310: per-command timeout with custom signal (`with signal NAME`) and
//! kill-after grace (`and [then] kill after DURATION`), plus `--what-if`
//! fingerprint sensitivity to timeout configuration.
//!
//! All spawned children and temp files are owned temporary fixtures; no host
//! processes are targeted.

use flow::ast::{StepKind, TimeoutSignal};
use flow::parser::parse;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::thread;

#[path = "common/portable_shell.rs"]
mod portable_shell;

#[cfg(unix)]
fn invoke(dir: &Path, args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(6);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("test exceeded external timeout");
        }
        thread::sleep(Duration::from_millis(5));
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    Output {
        status,
        stdout,
        stderr,
    }
}

#[test]
fn parses_timeout_with_kill_after_and_signal_variants() {
    let cases = [
        (
            "run \"sleep\" with arguments [5] and timeout 2 seconds and kill after 500 milliseconds\n",
            2_000,
            Some(500),
            None,
        ),
        (
            "run \"sleep\" with arguments [5] and timeout 2 seconds and then kill after 1 second\n",
            2_000,
            Some(1_000),
            None,
        ),
        (
            "run \"sleep\" with arguments [5] and timeout 2 seconds with signal TERM\n",
            2_000,
            None,
            Some(TimeoutSignal::Term),
        ),
        (
            "run \"sleep\" with arguments [5] and timeout 2 seconds with signal INT and kill after 250 milliseconds\n",
            2_000,
            Some(250),
            Some(TimeoutSignal::Int),
        ),
        (
            "run \"sleep\" with arguments [5] and timeout 2 seconds and kill after 250 milliseconds with signal sighup\n",
            2_000,
            Some(250),
            Some(TimeoutSignal::Hup),
        ),
        (
            "run \"sleep\" with arguments [5] and timeout 1 seconds and then kill after 100 milliseconds with signal KILL and keep status as st\n",
            1_000,
            Some(100),
            Some(TimeoutSignal::Kill),
        ),
    ];
    for (source, expected_timeout, expected_grace, expected_signal) in cases {
        let program = parse(source).unwrap_or_else(|err| panic!("{source}: {err:#}"));
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!("expected invocation for {source}");
        };
        assert_eq!(call.timeout_ms, Some(expected_timeout), "{source}");
        assert_eq!(call.kill_after_ms, expected_grace, "{source}");
        assert_eq!(call.timeout_signal, expected_signal, "{source}");
    }
}

#[test]
fn rejects_invalid_kill_after_and_signal_syntax_and_combinations() {
    let invalid = [
        (
            "run \"x\" and timeout 1 seconds and kill after 0 milliseconds\n",
            "greater than zero",
        ),
        (
            "run \"x\" and timeout 1 seconds and kill after abc seconds\n",
            "whole number",
        ),
        (
            "run \"x\" and timeout 1 seconds and kill after 1\n",
            "expected a kill after unit",
        ),
        (
            "run \"x\" and timeout 1 seconds and kill after 2 decades\n",
            "unsupported kill after unit",
        ),
        (
            "run \"x\" and timeout 1 seconds with signal\n",
            "expected a timeout signal name",
        ),
        (
            "run \"x\" and timeout 1 seconds with signal USR2\n",
            "unsupported timeout signal",
        ),
        (
            "run \"x\" and timeout 1 seconds and kill after 1 seconds and then kill after 2 seconds\n",
            "duplicate `kill after`",
        ),
        (
            "run \"x\" and timeout 1 seconds with signal TERM with signal HUP\n",
            "duplicate `with signal`",
        ),
        (
            "run \"x\" and timeout 1 seconds and kill after 100 milliseconds and cache\n",
            "cannot be combined",
        ),
        (
            "if run \"x\" and timeout 1 seconds and kill after 100 milliseconds succeeds\n",
            "cannot use `and timeout`",
        ),
        (
            "run \"x\" and timeout 1 seconds with signal INT interactively\n",
            "cannot use `and timeout`",
        ),
    ];
    for (source, expected) in invalid {
        let err = parse(source).expect_err(source);
        let message = format!("{err:#}");
        assert!(
            message.contains(expected),
            "source={source:?} expected substring={expected:?} got={message:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn sigterm_trapping_shell_child_escalates_to_sigkill_after_kill_after_grace() {
    let dir = tempfile::tempdir().unwrap();
    let script = "\
echo $$ > pid
trap 'echo got-term > trapped' TERM
echo ready > ready
while true; do sleep 1; done
";
    fs::write(
        dir.path().join("case.program"),
        format!(
            "try\n  run \"/bin/sh\" with arguments [\"-c\", {:?}] and timeout 300 milliseconds and kill after 250 milliseconds with signal TERM\ncatch failure\n  then encode failure as json\n",
            script
        ),
    )
    .unwrap();
    let started = Instant::now();
    let result = invoke(dir.path(), &["case.program"]);
    let elapsed = started.elapsed();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let caught: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(caught["kind"], "timeout", "{caught}");
    assert_eq!(caught["timeout_ms"], 300, "{caught}");
    assert_eq!(caught["kill_after_ms"], 250, "{caught}");
    assert_eq!(caught["timeout_signal"], "TERM", "{caught}");
    assert_eq!(
        caught["signal"],
        serde_json::json!(libc::SIGKILL),
        "expected escalation to SIGKILL after grace: {caught}"
    );
    assert!(
        dir.path().join("trapped").exists(),
        "child should have received SIGTERM before SIGKILL"
    );
    assert!(
        elapsed >= Duration::from_millis(450),
        "should wait timeout (300ms) + kill-after grace (250ms), elapsed={elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "child should be force-killed promptly after grace, elapsed={elapsed:?}"
    );
    let pid: i32 = fs::read_to_string(dir.path().join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: signal 0 only probes whether `pid` exists; it sends no signal or pointer.
    let probe = unsafe { libc::kill(pid, 0) };
    assert_eq!(probe, -1, "owned child {pid} leaked");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[cfg(unix)]
#[test]
fn custom_int_signal_stops_sigterm_trapping_child_before_kill_after_grace() {
    let dir = tempfile::tempdir().unwrap();
    let script = "\
echo $$ > pid
trap '' TERM
trap 'echo got-int > marker; exit 0' INT
while true; do sleep 1; done
";
    fs::write(
        dir.path().join("case.program"),
        format!(
            "try\n  run \"/bin/sh\" with arguments [\"-c\", {:?}] and timeout 300 milliseconds and then kill after 2000 milliseconds with signal INT\ncatch failure\n  then encode failure as json\n",
            script
        ),
    )
    .unwrap();
    let started = Instant::now();
    let result = invoke(dir.path(), &["case.program"]);
    let elapsed = started.elapsed();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let caught: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(caught["kind"], "timeout", "{caught}");
    assert_eq!(caught["timeout_ms"], 300, "{caught}");
    assert_eq!(caught["kill_after_ms"], 2_000, "{caught}");
    assert_eq!(caught["timeout_signal"], "INT", "{caught}");
    assert_eq!(
        caught["signal"],
        serde_json::json!(libc::SIGINT),
        "child exited on SIGINT and must not have been escalated to SIGKILL: {caught}"
    );
    assert!(
        dir.path().join("marker").exists(),
        "child should have trapped SIGINT"
    );
    assert!(
        elapsed < Duration::from_millis(1_800),
        "child exited on INT and should not wait the full 2s kill-after grace: {elapsed:?}"
    );
}

#[cfg(unix)]
#[test]
fn sigkill_timeout_signal_skips_grace_wait() {
    let dir = tempfile::tempdir().unwrap();
    let script = "trap '' TERM\nwhile true; do sleep 1; done\n";
    fs::write(
        dir.path().join("case.program"),
        format!(
            "try\n  run \"/bin/sh\" with arguments [\"-c\", {:?}] and timeout 250 milliseconds and kill after 3000 milliseconds with signal KILL\ncatch failure\n  then encode failure as json\n",
            script
        ),
    )
    .unwrap();
    let started = Instant::now();
    let result = invoke(dir.path(), &["case.program"]);
    let elapsed = started.elapsed();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let caught: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(caught["kind"], "timeout", "{caught}");
    assert_eq!(caught["timeout_signal"], "KILL", "{caught}");
    assert_eq!(caught["signal"], serde_json::json!(libc::SIGKILL));
    assert!(
        elapsed < Duration::from_millis(2_000),
        "with signal KILL must not wait kill-after grace: {elapsed:?}"
    );
}

fn what_if_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("manifests")).unwrap();
    let script = dir
        .path()
        .join("worker.py")
        .to_string_lossy()
        .replace('\\', "/");
    fs::write(dir.path().join("worker.py"), "print('ok')\n").unwrap();
    let manifest = serde_json::json!({
        "name": "worker",
        "binary": portable_shell::python(),
        "parameters": {},
        "arguments": [{"literal": script}]
    });
    fs::write(
        dir.path().join("manifests/worker.json"),
        manifest.to_string(),
    )
    .unwrap();
    dir
}

#[test]
fn what_if_fingerprint_covers_per_command_timeout_bound() {
    let dir = what_if_fixture();
    let run_what_if = |source: &str| -> serde_json::Value {
        fs::write(dir.path().join("case.program"), source).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(dir.path())
            .args(["case.program", "--what-if", "--manifest-dir", "manifests"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let no_timeout = run_what_if("run worker\n");
    let one_sec = run_what_if("run worker and timeout 1 seconds\n");
    let two_sec = run_what_if("run worker and timeout 2 seconds\n");
    assert_ne!(no_timeout["fingerprint"], one_sec["fingerprint"]);
    assert_ne!(one_sec["fingerprint"], two_sec["fingerprint"]);
    assert_eq!(one_sec["plan"]["steps"][0]["timeout_ms"], 1_000);
    assert_eq!(two_sec["plan"]["steps"][0]["timeout_ms"], 2_000);
}

#[test]
fn what_if_fingerprint_and_diff_cover_kill_after_and_timeout_signal() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir
        .path()
        .join(if cfg!(windows) { "tool.exe" } else { "tool" });
    fs::write(&exe, b"fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let resolved = fs::canonicalize(&exe).unwrap();
    let declarations = [];
    let inputs = BTreeMap::new();
    let settings = flow::agent::what_if::RunSettings {
        declarations: &declarations,
        inputs: &inputs,
        cwd: dir.path(),
        capability_policy: None,
        data_flow_policy: None,
        manifest_dir: None,
        manifest_catalog: None,
        max_loop_iterations: flow::runtime::DEFAULT_MAX_LOOP_ITERATIONS,
        loop_budget_scope: flow::runtime::LoopBudgetScope::PerLoop,
    };
    let plan = |timeout_ms: u64, kill_after_ms: Option<u64>, signal: Option<&str>| {
        let mut step = serde_json::json!({
            "id": "s1",
            "line": 1,
            "binary": exe.to_string_lossy(),
            "process": true,
            "argv": ["5"],
            "resolved_path": resolved,
            "effective_path_hmac_sha256": "a",
            "timeout_ms": timeout_ms,
        });
        if let Some(ms) = kill_after_ms {
            step["kill_after_ms"] = serde_json::json!(ms);
        }
        if let Some(sig) = signal {
            step["timeout_signal"] = serde_json::json!(sig);
        }
        serde_json::json!({ "steps": [step] })
    };
    let (fp_base, s_base) =
        flow::agent::what_if::fingerprint(&plan(1000, None, None), &settings).unwrap();
    let r_base =
        flow::agent::what_if::report("case.program", &fp_base, plan(1000, None, None), s_base);

    let (fp_grace, s_grace) =
        flow::agent::what_if::fingerprint(&plan(1000, Some(250), None), &settings).unwrap();
    let r_grace = flow::agent::what_if::report(
        "case.program",
        &fp_grace,
        plan(1000, Some(250), None),
        s_grace,
    );

    let (fp_sig, s_sig) =
        flow::agent::what_if::fingerprint(&plan(1000, Some(250), Some("INT")), &settings).unwrap();
    let r_sig = flow::agent::what_if::report(
        "case.program",
        &fp_sig,
        plan(1000, Some(250), Some("INT")),
        s_sig,
    );

    assert_ne!(fp_base, fp_grace);
    assert_ne!(fp_grace, fp_sig);
    assert_eq!(
        flow::agent::what_if::describe_changes(&flow::agent::what_if::diff_reports(
            &r_base, &r_grace
        )),
        vec!["step s1: kill_after_ms changed".to_owned()]
    );
    assert_eq!(
        flow::agent::what_if::describe_changes(&flow::agent::what_if::diff_reports(
            &r_grace, &r_sig
        )),
        vec!["step s1: timeout_signal changed".to_owned()]
    );
}
