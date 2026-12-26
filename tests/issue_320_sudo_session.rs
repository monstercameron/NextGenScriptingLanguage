//! Integration tests for issue #320: runtime-owned sudo session (`SudoSessionManager`),
//! parent-death-contained keepalive process, `sudo.authorize`/`sudo.revoke`/`sudo.withhold`/
//! `sudo.status` applets and manifests, and `explain --json` session boundary reporting.
//!
//! All process tests use a fake `sudo` shell script inside a temporary directory and never
//! invoke real `sudo`.

use flow::agent::explain::{explain_json, explain_json_v1};
use flow::applets::execute_in_cwd;
use flow::manifest::Registry;
use flow::parser::parse;
use flow::privilege::sudo_session::{
    SudoError, SudoEvent, SudoMode, SudoProbeStatus, SudoSessionManager, SANITIZED_PATH,
    SUDO_BIN_ENV,
};
use serde_json::{json, Map, Value};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn json_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("expected JSON object")
}

#[cfg(unix)]
struct FakeSudo {
    _dir: tempfile::TempDir,
    bin: PathBuf,
    log: PathBuf,
    env_log: PathBuf,
    ticket: PathBuf,
    passwordless: PathBuf,
    fail_revoke: PathBuf,
}

#[cfg(unix)]
impl FakeSudo {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir for fake sudo");
        let bin = dir.path().join("fake-sudo");
        let log = dir.path().join("calls.log");
        let env_log = dir.path().join("env.log");
        let ticket = dir.path().join("ticket");
        let passwordless = dir.path().join("passwordless");
        let fail_auth = dir.path().join("fail_auth");
        let fail_revoke = dir.path().join("fail_revoke");

        let script = format!(
            "#!/bin/sh\n\
LOG='{}'\n\
ENV_LOG='{}'\n\
TICKET='{}'\n\
PASSWORDLESS='{}'\n\
FAIL_AUTH='{}'\n\
FAIL_REVOKE='{}'\n\
printf '%s\\n' \"$*\" >> \"$LOG\"\n\
printf 'PATH=%s LC_ALL=%s\\n' \"$PATH\" \"$LC_ALL\" >> \"$ENV_LOG\"\n\
if [ \"$#\" -eq 1 ] && [ \"$1\" = \"true\" ]; then\n\
    if [ -e \"$FAIL_AUTH\" ]; then\n\
        exit 1\n\
    fi\n\
    : > \"$TICKET\"\n\
    exit 0\n\
fi\n\
if [ \"$#\" -eq 2 ] && [ \"$1\" = \"-n\" ] && [ \"$2\" = \"true\" ]; then\n\
    if [ -e \"$TICKET\" ] || [ -e \"$PASSWORDLESS\" ]; then\n\
        exit 0\n\
    fi\n\
    exit 1\n\
fi\n\
if [ \"$#\" -eq 3 ] && [ \"$1\" = \"-N\" ] && [ \"$2\" = \"-n\" ] && [ \"$3\" = \"true\" ]; then\n\
    if [ -e \"$PASSWORDLESS\" ]; then\n\
        exit 0\n\
    fi\n\
    exit 1\n\
fi\n\
if [ \"$#\" -eq 1 ] && [ \"$1\" = \"-k\" ]; then\n\
    if [ -e \"$FAIL_REVOKE\" ]; then\n\
        exit 1\n\
    fi\n\
    rm -f \"$TICKET\"\n\
    exit 0\n\
fi\n\
exit 2\n",
            log.display(),
            env_log.display(),
            ticket.display(),
            passwordless.display(),
            fail_auth.display(),
            fail_revoke.display(),
        );

        fs::write(&bin, script).expect("write fake sudo script");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))
            .expect("chmod fake sudo script");

        Self {
            _dir: dir,
            bin,
            log,
            env_log,
            ticket,
            passwordless,
            fail_revoke,
        }
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn env_lines(&self) -> Vec<String> {
        fs::read_to_string(&self.env_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn has_ticket(&self) -> bool {
        self.ticket.exists()
    }

    fn set_passwordless(&self, enabled: bool) {
        if enabled {
            fs::write(&self.passwordless, b"").expect("enable passwordless");
        } else {
            let _ = fs::remove_file(&self.passwordless);
        }
    }

    fn set_fail_revoke(&self, enabled: bool) {
        if enabled {
            fs::write(&self.fail_revoke, b"").expect("enable fail_revoke");
        } else {
            let _ = fs::remove_file(&self.fail_revoke);
        }
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // SAFETY: kill with signal 0 checks process existence without delivering a signal.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(unix)]
fn wait_for_condition(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    predicate()
}

#[cfg(unix)]
#[test]
fn fake_sudo_lifecycle_authorize_keepalive_status_withhold_revoke() {
    let fake = FakeSudo::new();
    let mut manager = SudoSessionManager::new(
        Some(fake.bin.clone().into_os_string()),
        Duration::from_millis(80),
    );

    // Before authorization, status reports needs_password with no live keepalive.
    let initial = manager.status();
    assert_eq!(initial.status, SudoProbeStatus::NeedsPassword);
    assert!(!initial.authorized);
    assert!(!initial.active);
    assert!(!initial.withheld);
    assert!(!initial.keepalive_running);
    assert_eq!(initial.keepalive_pid, None);

    // Authorize in cached mode: creates ticket and spawns keepalive.
    let authorized = manager.authorize(SudoMode::Cached).expect("authorize");
    assert!(authorized.ok);
    assert_eq!(authorized.events, vec![SudoEvent::Authorized]);
    assert!(authorized.active);
    assert!(!authorized.withheld);
    assert_eq!(authorized.mode, Some(SudoMode::Cached));
    assert!(authorized.keepalive_running);
    let keepalive_pid = authorized.keepalive_pid.expect("keepalive pid");
    assert!(pid_alive(keepalive_pid));
    assert!(fake.has_ticket());

    // Keepalive refreshes via `-n true` using sanitized PATH and LC_ALL=C.
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            fake.calls().iter().any(|line| line == "-n true")
        }),
        "expected keepalive refresh call, got {:?}",
        fake.calls()
    );
    let expected_env = format!("PATH={SANITIZED_PATH} LC_ALL=C");
    assert!(
        fake.env_lines().iter().all(|line| line == &expected_env),
        "expected sanitized env on every sudo call, got {:?}",
        fake.env_lines()
    );

    // Status while active reports cached.
    let active_status = manager.status();
    assert_eq!(active_status.status, SudoProbeStatus::Cached);
    assert!(active_status.authorized);
    assert!(active_status.active);
    assert!(active_status.keepalive_running);

    // While active, elevated command helper uses `sudo -n --`.
    let active_call = manager.sudo_call_for_command(&[OsString::from("pacman")]);
    assert_eq!(
        active_call.argv,
        vec![
            OsString::from("sudo"),
            OsString::from("-n"),
            OsString::from("--"),
            OsString::from("pacman"),
        ]
    );

    // Withhold stops keepalive, revokes ticket, and blocks credential reuse.
    let withheld = manager.withhold();
    assert!(withheld.ok);
    assert_eq!(
        withheld.events,
        vec![SudoEvent::Revoked, SudoEvent::Withheld]
    );
    assert!(!withheld.active);
    assert!(withheld.withheld);
    assert!(!withheld.keepalive_running);
    assert!(!fake.has_ticket());
    assert!(
        !pid_alive(keepalive_pid),
        "keepalive must be stopped and reaped"
    );

    // Once withheld, command helper switches to `sudo -N` (no-update).
    let withheld_call = manager.sudo_call_for_command(&[OsString::from("makepkg")]);
    assert_eq!(
        withheld_call.argv,
        vec![
            OsString::from("sudo"),
            OsString::from("-N"),
            OsString::from("makepkg"),
        ]
    );

    // Even if a stale ticket somehow reappeared on disk, probing while withheld uses `-N -n true`
    // and refuses to report `cached`.
    fs::write(&fake.ticket, b"").expect("simulate stale ticket");
    let withheld_status = manager.status();
    assert_eq!(withheld_status.status, SudoProbeStatus::NeedsPassword);
    assert!(withheld_status.withheld);
    assert!(fake.calls().iter().any(|line| line == "-N -n true"));

    // Re-authorization after withhold is refused fail-closed.
    assert_eq!(
        manager.authorize(SudoMode::Cached),
        Err(SudoError::NotUnauthorized)
    );

    // Revoke after withhold is idempotent (ticket was already revoked).
    let revoked = manager.revoke();
    assert!(revoked.ok);
    assert!(revoked.events.is_empty());
    assert!(!revoked.active);
    assert!(!revoked.keepalive_running);
}

#[cfg(unix)]
#[test]
fn drop_stops_keepalive_before_revoking_credential() {
    let fake = FakeSudo::new();
    let keepalive_pid;
    {
        let mut manager = SudoSessionManager::new(
            Some(fake.bin.clone().into_os_string()),
            Duration::from_millis(80),
        );
        let report = manager.authorize(SudoMode::Cached).expect("authorize");
        keepalive_pid = report.keepalive_pid.expect("keepalive pid");
        assert!(fake.has_ticket());
        assert!(pid_alive(keepalive_pid));
    }

    assert!(!pid_alive(keepalive_pid), "drop must stop keepalive child");
    assert!(!fake.has_ticket(), "drop must revoke sudo ticket");
    let calls = fake.calls();
    assert_eq!(
        calls.last().map(String::as_str),
        Some("-k"),
        "expected final call on drop to be `-k`, got {calls:?}"
    );
}

#[cfg(unix)]
#[test]
fn per_command_mode_withholds_without_prompting_or_keepalive() {
    let fake = FakeSudo::new();
    let mut manager = SudoSessionManager::new(
        Some(fake.bin.clone().into_os_string()),
        Duration::from_millis(80),
    );

    let report = manager
        .authorize(SudoMode::PerCommand)
        .expect("per_command authorize");
    assert!(report.ok);
    assert_eq!(report.events, vec![SudoEvent::Withheld]);
    assert!(!report.active);
    assert!(report.withheld);
    assert_eq!(report.mode, Some(SudoMode::PerCommand));
    assert!(!report.keepalive_running);
    assert_eq!(report.keepalive_pid, None);
    assert!(
        fake.calls().is_empty(),
        "per_command must not call sudo true"
    );

    let call = manager.sudo_call_for_command(&[OsString::from("yay")]);
    assert_eq!(
        call.argv,
        vec![
            OsString::from("sudo"),
            OsString::from("-N"),
            OsString::from("yay"),
        ]
    );
}

#[cfg(unix)]
#[test]
fn status_reports_passwordless_and_unavailable_and_withhold_reports_revoke_failure() {
    let fake = FakeSudo::new();
    fake.set_passwordless(true);
    let mut manager = SudoSessionManager::new(
        Some(fake.bin.clone().into_os_string()),
        Duration::from_secs(60),
    );
    assert_eq!(manager.status().status, SudoProbeStatus::Passwordless);

    fake.set_passwordless(false);
    manager.authorize(SudoMode::Cached).expect("authorize");
    fake.set_fail_revoke(true);
    let withheld = manager.withhold();
    assert!(!withheld.ok);
    assert_eq!(
        withheld.events,
        vec![SudoEvent::RevokeFailed, SudoEvent::Withheld]
    );
    assert!(manager.credential_may_be_live());
    // Clear failure so subsequent revoke succeeds and leaves no ticket.
    fake.set_fail_revoke(false);
    let revoked = manager.revoke();
    assert!(revoked.ok);
    assert_eq!(revoked.events, vec![SudoEvent::Revoked]);
    assert!(!fake.has_ticket());

    let missing = PathBuf::from("/nonexistent-execute-sudo-320/sudo");
    let mut unavailable =
        SudoSessionManager::new(Some(missing.into_os_string()), Duration::from_secs(60));
    assert_eq!(unavailable.status().status, SudoProbeStatus::Unavailable);
}

#[cfg(unix)]
#[test]
fn in_process_applets_dispatch_via_execute_sudo_bin() {
    let fake = FakeSudo::new();
    let dir = tempfile::tempdir().expect("cwd tempdir");
    std::env::set_var(SUDO_BIN_ENV, &fake.bin);

    // Invalid mode argument is rejected without changing session state.
    let bad = execute_in_cwd(
        "sudo.authorize",
        &json_map(json!({"mode": "invalid"})),
        b"",
        dir.path(),
    );
    assert!(bad.is_err());

    let status_before =
        execute_in_cwd("sudo.status", &Map::new(), b"", dir.path()).expect("sudo.status");
    assert_eq!(status_before["status"], "needs_password");

    let auth = execute_in_cwd(
        "sudo.authorize",
        &json_map(json!({"mode": "cached"})),
        b"",
        dir.path(),
    )
    .expect("sudo.authorize");
    assert_eq!(auth["ok"], true);
    assert_eq!(auth["active"], true);
    assert_eq!(auth["keepalive_running"], true);
    let pid = auth["keepalive_pid"].as_u64().expect("keepalive_pid") as u32;
    assert!(pid_alive(pid));

    let status_active =
        execute_in_cwd("sudo.status", &Map::new(), b"", dir.path()).expect("sudo.status active");
    assert_eq!(status_active["status"], "cached");

    let withheld =
        execute_in_cwd("sudo.withhold", &Map::new(), b"", dir.path()).expect("sudo.withhold");
    assert_eq!(withheld["ok"], true);
    assert_eq!(withheld["withheld"], true);
    assert_eq!(withheld["keepalive_running"], false);
    assert!(!pid_alive(pid));

    let status_after =
        execute_in_cwd("sudo.status", &Map::new(), b"", dir.path()).expect("sudo.status after");
    assert_eq!(status_after["status"], "needs_password");

    let revoked = execute_in_cwd("sudo.revoke", &Map::new(), b"", dir.path()).expect("sudo.revoke");
    assert_eq!(revoked["ok"], true);
    assert_eq!(revoked["active"], false);

    std::env::remove_var(SUDO_BIN_ENV);
}

fn load_sudo_registry(dir: &Path) -> Registry {
    let manifests = dir.join("manifests");
    fs::create_dir_all(&manifests).expect("create temp manifest dir");
    let repo_manifests = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    for file in [
        "core.sudo_authorize.json",
        "core.sudo_revoke.json",
        "core.sudo_withhold.json",
        "core.sudo_status.json",
    ] {
        fs::copy(repo_manifests.join(file), manifests.join(file))
            .unwrap_or_else(|error| panic!("copy {file}: {error}"));
    }
    fs::write(
        manifests.join("plain.echo.json"),
        json!({
            "name": "plain.echo",
            "binary": "@execute-applet",
            "accepts_stdin": false,
            "parameters": {},
            "arguments": [{"literal": "text.trim"}, {"literal": "--args"}, {"json_arguments": true}],
            "contract": {
                "version": 1,
                "backend": "in_process",
                "lifecycle": {"kind": "oneshot"},
                "capabilities": ["text.transform"],
                "effects": ["text.transform"]
            }
        })
        .to_string(),
    )
    .expect("write plain manifest");
    Registry::load(&manifests).expect("load sudo manifests")
}

#[test]
fn sudo_manifests_validate_and_explain_preserves_non_sudo_schema() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = load_sudo_registry(dir.path());

    // Non-sudo plans keep the exact existing shape without sudo_session keys.
    let plain_prog = parse("run plain.echo\n").expect("parse plain program");
    let plain_v2 = explain_json(&plain_prog, &registry, "plain.program").expect("explain v2");
    assert!(plain_v2.get("sudo_session").is_none());
    assert!(plain_v2["summary"].get("sudo_session").is_none());
    assert!(plain_v2["summary"].get("sudo_session_events").is_none());
    assert!(plain_v2["steps"][0].get("sudo_session").is_none());
    assert_eq!(plain_v2["steps"][0]["privileged"], false);
    assert_eq!(plain_v2["summary"]["privileged"], false);

    let plain_v1 = explain_json_v1(&plain_prog, &registry, "plain.program").expect("explain v1");
    assert!(plain_v1.get("sudo_session").is_none());
    assert!(plain_v1["summary"].get("sudo_session").is_none());

    // Ported omarchy-update skeleton shows session boundaries and marks sudo.authorize privileged.
    let update_prog = parse(
        "run sudo.authorize with mode \"cached\"\n\
         run plain.echo\n\
         run sudo.withhold\n\
         run sudo.status\n\
         run sudo.revoke\n",
    )
    .expect("parse update skeleton");
    let plan = explain_json(&update_prog, &registry, "omarchy-update.program").expect("explain");
    assert_eq!(plan["summary"]["sudo_session"], true);
    assert_eq!(plan["summary"]["sudo_session_events"], 4);
    assert_eq!(plan["summary"]["privileged"], true);
    assert_eq!(plan["summary"]["privileged_invocations"], 1);

    let steps = plan["steps"].as_array().expect("steps array");
    assert_eq!(steps[0]["applet"], "sudo.authorize");
    assert_eq!(steps[0]["sudo_session"], "authorize");
    assert_eq!(steps[0]["privileged"], true);
    assert_eq!(steps[1]["applet"], "plain.echo");
    assert!(steps[1].get("sudo_session").is_none());
    assert_eq!(steps[1]["privileged"], false);
    assert_eq!(steps[2]["applet"], "sudo.withhold");
    assert_eq!(steps[2]["sudo_session"], "withhold");
    assert_eq!(steps[2]["privileged"], false);
    assert_eq!(steps[3]["applet"], "sudo.status");
    assert_eq!(steps[3]["sudo_session"], "status");
    assert_eq!(steps[3]["privileged"], false);
    assert_eq!(steps[4]["applet"], "sudo.revoke");
    assert_eq!(steps[4]["sudo_session"], "revoke");
    assert_eq!(steps[4]["privileged"], false);

    let events = plan["sudo_session"].as_array().expect("sudo_session array");
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["action"], "authorize");
    assert_eq!(events[0]["mode"], "cached");
    assert_eq!(events[1]["action"], "withhold");
    assert_eq!(events[2]["action"], "status");
    assert_eq!(events[3]["action"], "revoke");

    // per_command mode is reflected accurately in explain output.
    let per_cmd_prog = parse("run sudo.authorize with mode \"per_command\"\n").expect("parse");
    let per_cmd_plan = explain_json(&per_cmd_prog, &registry, "per-cmd.program").expect("explain");
    assert_eq!(per_cmd_plan["sudo_session"][0]["mode"], "per_command");
    assert_eq!(per_cmd_plan["steps"][0]["privileged"], true);
}

#[test]
fn explain_marks_unresolved_sudo_authorize_privileged() {
    let registry = Registry::default();
    let prog = parse("run sudo.authorize\nrun sudo.revoke\n").expect("parse");
    let plan = explain_json(&prog, &registry, "unresolved.program").expect("explain");
    assert_eq!(plan["summary"]["sudo_session"], true);
    assert_eq!(plan["summary"]["sudo_session_events"], 2);
    assert_eq!(plan["summary"]["privileged"], true);
    assert_eq!(plan["steps"][0]["sudo_session"], "authorize");
    assert_eq!(plan["steps"][0]["privileged"], true);
    assert_eq!(plan["steps"][1]["sudo_session"], "revoke");
    assert_eq!(plan["steps"][1]["resolved"], false);
}
