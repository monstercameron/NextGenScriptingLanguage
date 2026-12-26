//! Integration tests for the extended `execute doctor` checks (#424).
//!
//! All tests inject a deterministic [`DoctorProbeEnv`] fake so they never probe
//! or mutate the real host session, sockets, or filesystem.

use flow::doctor::{
    exit_code, overall_status, parse_doctor_args, run_checks_with_env, CommandOutcome, DirState,
    DoctorOptions, DoctorProbeEnv, Environment, FileKind, OverallStatus, Platform, ReadinessState,
    SocketProbe, Status, CACHE_PERMS_ID, DAEMON_SOCKET_ID, HELPER_APPLET_SIDECAR_ID,
    HELPER_MODEL_SIDECAR_ID, HYPRLAND_SOCKET_ID, MANIFEST_DIR_TRUST_ID, MODEL_RUNTIME_ID,
    PRIVILEGE_TOOLS_ID, PROTOCOL, QUICKSHELL_ID, STATE_PERMS_ID, SYSTEMD_USER_ID,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const VERSION: &str = "0.9.0-rc.5";
const APPLET_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MODEL_HASH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct MockDoctorEnv {
    platform: Platform,
    version: String,
    exe: Option<PathBuf>,
    vars: BTreeMap<String, String>,
    kinds: BTreeMap<PathBuf, FileKind>,
    dir_states: BTreeMap<PathBuf, DirState>,
    listings: BTreeMap<PathBuf, Result<Vec<String>, String>>,
    versions: BTreeMap<PathBuf, Result<String, String>>,
    trust: BTreeMap<PathBuf, Result<(), String>>,
    bundled: Result<Vec<String>, String>,
    bundled_digests: BTreeMap<String, String>,
    digests: BTreeMap<PathBuf, Result<String, String>>,
    text_files: BTreeMap<PathBuf, Result<String, String>>,
    uid: Option<u32>,
    owners: BTreeMap<PathBuf, Result<(u32, u32), String>>,
    path_tools: BTreeMap<String, PathBuf>,
    command_results: BTreeMap<String, Result<CommandOutcome, String>>,
    hyprland_socket: SocketProbe,
    systemd_user: SocketProbe,
    daemon_socket: SocketProbe,
    model_runtime: (ReadinessState, String),
}

impl Environment for MockDoctorEnv {
    fn platform(&self) -> Platform {
        self.platform
    }

    fn build_version(&self) -> &str {
        &self.version
    }

    fn env_var(&self, name: &str) -> Option<String> {
        self.vars.get(name).cloned()
    }

    fn current_exe(&self) -> Option<PathBuf> {
        self.exe.clone()
    }

    fn file_kind(&self, path: &Path) -> Result<FileKind, String> {
        Ok(self.kinds.get(path).copied().unwrap_or(FileKind::Missing))
    }

    fn dir_state(&self, path: &Path) -> DirState {
        self.dir_states
            .get(path)
            .copied()
            .unwrap_or(DirState::NotWritable)
    }

    fn list_names(&self, dir: &Path) -> Result<Vec<String>, String> {
        self.listings
            .get(dir)
            .cloned()
            .unwrap_or_else(|| Err("no such directory".to_owned()))
    }

    fn helper_version(&self, helper: &Path) -> Result<String, String> {
        self.versions
            .get(helper)
            .cloned()
            .unwrap_or_else(|| Err("not runnable".to_owned()))
    }

    fn find_on_path(&self, binary: &str) -> Option<PathBuf> {
        self.path_tools.get(binary).cloned()
    }

    fn bundled_manifest_files(&self) -> Result<Vec<String>, String> {
        self.bundled.clone()
    }

    fn bundled_manifest_digests(&self) -> Result<Vec<(String, String)>, String> {
        let files = self.bundled.clone()?;
        Ok(files
            .into_iter()
            .map(|file| {
                let digest = self
                    .bundled_digests
                    .get(&file)
                    .cloned()
                    .unwrap_or_else(|| format!("sha-{file}"));
                (file, digest)
            })
            .collect())
    }

    fn file_digest(&self, path: &Path) -> Result<String, String> {
        self.digests
            .get(path)
            .cloned()
            .unwrap_or_else(|| Err("unreadable".to_owned()))
    }

    fn helper_trust(&self, helper: &Path, _name: &str) -> Result<(), String> {
        self.trust
            .get(helper)
            .cloned()
            .unwrap_or_else(|| Err("refused".to_owned()))
    }

    fn current_uid(&self) -> Option<u32> {
        self.uid
    }

    fn unix_owner_and_mode(&self, path: &Path) -> Result<(u32, u32), String> {
        self.owners
            .get(path)
            .cloned()
            .unwrap_or_else(|| Err("no such entry".to_owned()))
    }
}

impl DoctorProbeEnv for MockDoctorEnv {
    fn read_text_file(&self, path: &Path) -> Result<String, String> {
        self.text_files
            .get(path)
            .cloned()
            .unwrap_or_else(|| Err("not found".to_owned()))
    }

    fn probe_hyprland_socket(&self, _socket_path: &Path) -> SocketProbe {
        self.hyprland_socket.clone()
    }

    fn probe_systemd_user(&self) -> SocketProbe {
        self.systemd_user.clone()
    }

    fn run_command(&self, binary: &str, _args: &[&str]) -> Result<CommandOutcome, String> {
        self.command_results
            .get(binary)
            .cloned()
            .unwrap_or_else(|| Err(format!("{binary} not runnable")))
    }

    fn probe_daemon_socket(&self, _socket_path: &Path) -> SocketProbe {
        self.daemon_socket.clone()
    }

    fn probe_model_runtime(&self) -> (ReadinessState, String) {
        self.model_runtime.clone()
    }
}

fn bin_dir() -> PathBuf {
    PathBuf::from("/opt/execute/bin")
}

fn manifest_dir() -> PathBuf {
    PathBuf::from("/opt/execute/share/execute/manifests")
}

fn state_dir() -> PathBuf {
    PathBuf::from("/home/u/.local/state/execute")
}

fn healthy_desktop() -> MockDoctorEnv {
    let mut env = MockDoctorEnv {
        platform: Platform::Linux,
        version: VERSION.to_owned(),
        exe: Some(bin_dir().join("execute")),
        vars: BTreeMap::new(),
        kinds: BTreeMap::new(),
        dir_states: BTreeMap::new(),
        listings: BTreeMap::new(),
        versions: BTreeMap::new(),
        trust: BTreeMap::new(),
        bundled: Ok(vec!["awk.json".to_owned(), "cat.json".to_owned()]),
        bundled_digests: BTreeMap::new(),
        digests: BTreeMap::new(),
        text_files: BTreeMap::new(),
        uid: Some(1000),
        owners: BTreeMap::new(),
        path_tools: BTreeMap::new(),
        command_results: BTreeMap::new(),
        hyprland_socket: SocketProbe::Reachable("accepted connection".to_owned()),
        systemd_user: SocketProbe::Reachable("user manager is running".to_owned()),
        daemon_socket: SocketProbe::Reachable("accepted connection".to_owned()),
        model_runtime: (
            ReadinessState::Ready,
            "execute-model passes trust gate and endpoint is reachable".to_owned(),
        ),
    };
    for (key, value) in [
        ("HOME", "/home/u"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("HYPRLAND_INSTANCE_SIGNATURE", "sig-123"),
        ("WAYLAND_DISPLAY", "wayland-1"),
    ] {
        env.vars.insert(key.to_owned(), value.to_owned());
    }
    for (name, digest) in [
        ("execute-applet", APPLET_HASH),
        ("execute-model", MODEL_HASH),
    ] {
        let helper = bin_dir().join(name);
        let sidecar = bin_dir().join(format!("{name}.sha256"));
        env.kinds.insert(helper.clone(), FileKind::File);
        env.trust.insert(helper.clone(), Ok(()));
        env.versions
            .insert(helper.clone(), Ok(format!("{name} {VERSION}")));
        env.digests.insert(helper, Ok(digest.to_owned()));
        env.kinds.insert(sidecar.clone(), FileKind::File);
        env.text_files
            .insert(sidecar, Ok(format!("{digest}  {name}\n")));
    }
    env.kinds.insert(manifest_dir(), FileKind::Directory);
    env.owners.insert(manifest_dir(), Ok((0, 0o755)));
    env.listings.insert(
        manifest_dir(),
        Ok(vec!["awk.json".to_owned(), "cat.json".to_owned()]),
    );
    for name in ["awk.json", "cat.json"] {
        env.digests
            .insert(manifest_dir().join(name), Ok(format!("sha-{name}")));
    }
    let runtime = PathBuf::from("/run/user/1000");
    env.kinds.insert(runtime.clone(), FileKind::Directory);
    env.owners.insert(runtime, Ok((1000, 0o700)));
    env.dir_states
        .insert(PathBuf::from("/home/u"), DirState::Writable);
    env.kinds.insert(state_dir(), FileKind::Directory);
    env.dir_states.insert(state_dir(), DirState::Writable);
    env.owners.insert(state_dir(), Ok((1000, 0o700)));
    for tool in ["quickshell", "pkexec", "sudo", "loginctl"] {
        env.path_tools
            .insert(tool.to_owned(), PathBuf::from(format!("/usr/bin/{tool}")));
    }
    env.command_results.insert(
        "quickshell".to_owned(),
        Ok(CommandOutcome {
            success: true,
            stdout: "quickshell 0.1.0\n".to_owned(),
            stderr: String::new(),
        }),
    );
    env
}

fn find_check<'a>(checks: &'a [flow::doctor::Check], id: &str) -> &'a flow::doctor::Check {
    checks
        .iter()
        .find(|check| check.id == id)
        .unwrap_or_else(|| panic!("missing check {id}"))
}

#[test]
fn healthy_desktop_reports_ok_and_exit_zero_in_normal_and_strict_modes() {
    let env = healthy_desktop();
    let report = run_checks_with_env(&env, &DoctorOptions::default());
    assert_eq!(report.protocol, PROTOCOL);
    assert_eq!(report.overall, OverallStatus::Ok);
    assert_eq!(report.exit_code(), 0);
    assert!(!report.has_failures());
    assert_eq!(
        find_check(&report.checks, HELPER_APPLET_SIDECAR_ID).status,
        Status::Ok
    );
    assert_eq!(
        find_check(&report.checks, HELPER_MODEL_SIDECAR_ID).status,
        Status::Ok
    );
    assert_eq!(
        find_check(&report.checks, MANIFEST_DIR_TRUST_ID).status,
        Status::Ok
    );
    assert_eq!(
        find_check(&report.checks, STATE_PERMS_ID).status,
        Status::Ok
    );
    assert_eq!(
        find_check(&report.checks, HYPRLAND_SOCKET_ID).status,
        Status::Ok
    );
    assert_eq!(
        find_check(&report.checks, SYSTEMD_USER_ID).status,
        Status::Ok
    );
    assert_eq!(find_check(&report.checks, QUICKSHELL_ID).status, Status::Ok);
    assert_eq!(
        find_check(&report.checks, PRIVILEGE_TOOLS_ID).status,
        Status::Ok
    );
    assert_eq!(
        find_check(&report.checks, DAEMON_SOCKET_ID).status,
        Status::Ok
    );
    assert_eq!(
        find_check(&report.checks, MODEL_RUNTIME_ID).status,
        Status::Ok
    );

    let strict_report = run_checks_with_env(
        &env,
        &DoctorOptions {
            strict: true,
            ..DoctorOptions::default()
        },
    );
    assert_eq!(strict_report.overall, OverallStatus::Ok);
    assert_eq!(strict_report.exit_code(), 0);
}

#[test]
fn headless_server_degrades_gracefully_with_warnings_and_skips() {
    let mut env = healthy_desktop();
    env.vars.remove("XDG_RUNTIME_DIR");
    env.vars.remove("HYPRLAND_INSTANCE_SIGNATURE");
    env.vars.remove("WAYLAND_DISPLAY");
    env.path_tools.remove("quickshell");
    env.path_tools.remove("pkexec");
    env.path_tools.remove("loginctl");
    env.systemd_user = SocketProbe::Unavailable("no user bus in container".to_owned());
    env.daemon_socket = SocketProbe::Unavailable("daemon not started".to_owned());
    env.model_runtime = (
        ReadinessState::Unavailable,
        "no model endpoint configured".to_owned(),
    );

    let report = run_checks_with_env(&env, &DoctorOptions::default());
    assert_eq!(report.overall, OverallStatus::Warn);
    assert_eq!(report.exit_code(), 0);
    assert!(!report.has_failures());
    assert_eq!(
        find_check(&report.checks, "desktop.xdg-runtime-dir").status,
        Status::Warn
    );
    assert_eq!(
        find_check(&report.checks, HYPRLAND_SOCKET_ID).status,
        Status::Skipped
    );
    assert_eq!(
        find_check(&report.checks, SYSTEMD_USER_ID).status,
        Status::Warn
    );
    assert_eq!(
        find_check(&report.checks, QUICKSHELL_ID).status,
        Status::Warn
    );
    assert_eq!(
        find_check(&report.checks, PRIVILEGE_TOOLS_ID).status,
        Status::Warn
    );
    assert_eq!(
        find_check(&report.checks, DAEMON_SOCKET_ID).status,
        Status::Skipped
    );
    let model = find_check(&report.checks, MODEL_RUNTIME_ID);
    assert_eq!(model.status, Status::Warn);
    assert!(model.detail.starts_with("unavailable:"));
    assert!(model.remedy.is_some());

    // Strict mode promotes warnings to failure and exit code 1.
    let strict_report = run_checks_with_env(
        &env,
        &DoctorOptions {
            strict: true,
            ..DoctorOptions::default()
        },
    );
    assert_eq!(strict_report.overall, OverallStatus::Fail);
    assert_eq!(strict_report.exit_code(), 1);
    assert!(strict_report.has_failures());
}

#[test]
fn broken_sidecar_hash_fails_with_remediation() {
    let mut env = healthy_desktop();
    let applet_sidecar = bin_dir().join("execute-applet.sha256");
    env.text_files.insert(
        applet_sidecar,
        Ok(format!("{}  execute-applet\n", "c".repeat(64))),
    );

    let report = run_checks_with_env(&env, &DoctorOptions::default());
    let sidecar = find_check(&report.checks, HELPER_APPLET_SIDECAR_ID);
    assert_eq!(sidecar.status, Status::Fail);
    assert!(sidecar.detail.contains("SHA-256 mismatch"));
    assert!(sidecar.remedy.is_some());
    assert_eq!(report.overall, OverallStatus::Fail);
    assert_eq!(report.exit_code(), 1);

    // Malformed sidecar also fails closed.
    let mut malformed_env = healthy_desktop();
    let model_sidecar = bin_dir().join("execute-model.sha256");
    malformed_env
        .text_files
        .insert(model_sidecar, Ok("not-a-valid-sha256\n".to_owned()));
    let malformed = run_checks_with_env(&malformed_env, &DoctorOptions::default());
    let check = find_check(&malformed.checks, HELPER_MODEL_SIDECAR_ID);
    assert_eq!(check.status, Status::Fail);
    assert!(check.detail.contains("malformed"));
    assert!(check.remedy.is_some());
}

#[test]
fn missing_sidecar_warns_without_failing_non_strict() {
    let mut env = healthy_desktop();
    env.kinds.remove(&bin_dir().join("execute-applet.sha256"));
    let report = run_checks_with_env(&env, &DoctorOptions::default());
    let check = find_check(&report.checks, HELPER_APPLET_SIDECAR_ID);
    assert_eq!(check.status, Status::Warn);
    assert!(check.remedy.is_some());
    assert_eq!(report.overall, OverallStatus::Warn);
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn world_writable_manifest_dir_is_refused() {
    let mut env = healthy_desktop();
    env.owners.insert(manifest_dir(), Ok((1000, 0o777)));
    let report = run_checks_with_env(&env, &DoctorOptions::default());
    let trust = find_check(&report.checks, MANIFEST_DIR_TRUST_ID);
    assert_eq!(trust.status, Status::Fail);
    assert!(trust.detail.contains("world-writable"));
    assert!(trust.detail.contains("group-writable"));
    assert!(trust.remedy.as_deref().unwrap_or("").contains("chmod"));
    assert_eq!(report.overall, OverallStatus::Fail);
    assert_eq!(report.exit_code(), 1);
}

#[test]
fn world_writable_state_and_cache_dirs_are_refused() {
    let mut env = healthy_desktop();
    let cache_dir = PathBuf::from("/tmp/execute-cache");
    env.owners.insert(state_dir(), Ok((1000, 0o777)));
    env.kinds.insert(cache_dir.clone(), FileKind::Directory);
    env.dir_states.insert(cache_dir.clone(), DirState::Writable);
    env.owners.insert(cache_dir.clone(), Ok((1000, 0o757)));

    let report = run_checks_with_env(
        &env,
        &DoctorOptions {
            cache_dir: Some(cache_dir),
            ..DoctorOptions::default()
        },
    );
    assert_eq!(
        find_check(&report.checks, STATE_PERMS_ID).status,
        Status::Fail
    );
    assert_eq!(
        find_check(&report.checks, CACHE_PERMS_ID).status,
        Status::Fail
    );
    assert_eq!(report.exit_code(), 1);
}

#[test]
fn model_runtime_degraded_reports_honest_warning_with_remediation() {
    let mut env = healthy_desktop();
    env.model_runtime = (
        ReadinessState::Degraded,
        "execute-model present but EXECUTE_MODEL_ENDPOINT is not set".to_owned(),
    );
    let report = run_checks_with_env(&env, &DoctorOptions::default());
    let check = find_check(&report.checks, MODEL_RUNTIME_ID);
    assert_eq!(check.status, Status::Warn);
    assert!(check.detail.starts_with("degraded:"));
    assert!(check.remedy.is_some());
    assert_eq!(report.overall, OverallStatus::Warn);
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn json_report_schema_includes_protocol_overall_counts_and_remediation() {
    let mut env = healthy_desktop();
    env.owners.insert(manifest_dir(), Ok((1000, 0o775)));
    env.model_runtime = (
        ReadinessState::Degraded,
        "endpoint latency elevated".to_owned(),
    );
    let report = run_checks_with_env(&env, &DoctorOptions::default());
    let json = report.render_json();

    assert_eq!(json["protocol"], "execute.doctor/1");
    assert_eq!(json["execute_version"], VERSION);
    assert_eq!(json["strict"], false);
    assert_eq!(json["overall"], "fail");
    assert_eq!(json["ok"], false);
    let counts = json["counts"].as_object().expect("counts object");
    assert!(counts.contains_key("ok"));
    assert!(counts.contains_key("warn"));
    assert!(counts.contains_key("fail"));
    assert!(counts.contains_key("skipped"));

    let checks = json["checks"].as_array().expect("checks array");
    assert_eq!(checks.len(), report.checks.len());
    for entry in checks {
        assert!(entry["id"].is_string());
        assert!(entry["title"].is_string());
        assert!(entry["status"].is_string());
        assert!(entry["detail"].is_string());
        let status = entry["status"].as_str().unwrap();
        if status == "fail" || status == "warn" {
            assert!(
                entry["remediation"].as_str().is_some_and(|s| !s.is_empty()),
                "missing remediation for {entry}"
            );
            assert_eq!(entry["remediation"], entry["remedy"]);
        } else {
            assert!(entry["remediation"].is_null());
        }
    }
}

#[test]
fn exit_code_and_strict_argument_parsing() {
    let mut env = healthy_desktop();
    env.model_runtime = (ReadinessState::Unavailable, "no endpoint".to_owned());
    let warn_checks = run_checks_with_env(&env, &DoctorOptions::default()).checks;
    assert_eq!(overall_status(&warn_checks, false), OverallStatus::Warn);
    assert_eq!(exit_code(&warn_checks, false), 0);
    assert_eq!(overall_status(&warn_checks, true), OverallStatus::Fail);
    assert_eq!(exit_code(&warn_checks, true), 1);

    let (json, opts) = parse_doctor_args(&[
        "--json".to_owned(),
        "--strict".to_owned(),
        "--cache-dir".to_owned(),
        "/var/cache/execute".to_owned(),
        "--manifest-dir".to_owned(),
        "/opt/manifests".to_owned(),
        "--daemon-socket".to_owned(),
        "/run/user/1000/execute.sock".to_owned(),
    ])
    .expect("valid doctor args");
    assert!(json);
    assert!(opts.strict);
    assert_eq!(opts.cache_dir, Some(PathBuf::from("/var/cache/execute")));
    assert_eq!(opts.manifest_dir, Some(PathBuf::from("/opt/manifests")));
    assert_eq!(
        opts.daemon_socket,
        Some(PathBuf::from("/run/user/1000/execute.sock"))
    );
    assert!(parse_doctor_args(&["--unknown".to_owned()]).is_err());
    assert!(parse_doctor_args(&["--cache-dir".to_owned()]).is_err());
}
