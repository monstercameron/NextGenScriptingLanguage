#![cfg(feature = "tooling")]

use flow::manifest::Registry;
use flow::service_deployment::{
    render_for_workflow, render_for_workflow_with_hardening_and_reliability,
    render_for_workflow_with_reliability, sd_notify_socket, HardeningMode, NotifyState,
    ServiceFormat, SystemdReliabilityOptions, WorkflowServiceRequest, MAX_START_LIMIT_BURST,
    MAX_START_LIMIT_INTERVAL_SEC, MAX_WATCHDOG_SEC,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use tempfile::tempdir;

fn has_line(unit: &str, expected: &str) -> bool {
    unit.lines().any(|line| line == expected)
}

fn line_index(unit: &str, prefix: &str) -> usize {
    unit.lines()
        .position(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("missing line starting with `{prefix}` in unit:\n{unit}"))
}

fn section_index(unit: &str, header: &str) -> usize {
    unit.lines()
        .position(|line| line == header)
        .unwrap_or_else(|| panic!("missing section `{header}` in unit:\n{unit}"))
}

struct Fixture {
    _dir: tempfile::TempDir,
    workflow: PathBuf,
    work_dir: PathBuf,
    executable: PathBuf,
    inputs: BTreeMap<String, String>,
    arguments: Vec<String>,
}

impl Fixture {
    fn new(workflow_source: &str, arguments: Vec<String>) -> Self {
        let dir = tempdir().unwrap();
        let workflow = dir.path().join("worker.program");
        fs::write(&workflow, workflow_source).unwrap();
        let work_dir = dir.path().join("work");
        fs::create_dir(&work_dir).unwrap();
        let executable = std::env::current_exe().unwrap();
        Self {
            _dir: dir,
            workflow,
            work_dir,
            executable,
            inputs: BTreeMap::new(),
            arguments,
        }
    }

    fn request(&self, format: ServiceFormat) -> WorkflowServiceRequest<'_> {
        WorkflowServiceRequest {
            format,
            workflow_path: &self.workflow,
            executable: &self.executable,
            working_directory: &self.work_dir,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: None,
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some("com.example.worker"),
            inputs: &self.inputs,
            program_arguments: &self.arguments,
            persistent: false,
        }
    }
}

const CRON_WORKFLOW: &str = "every 5 minutes\n  then encode \"heartbeat\" as json\n";

#[test]
fn default_reliability_options_match_legacy_systemd_rendering() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let request = fixture.request(ServiceFormat::Systemd);
    let legacy = render_for_workflow(&request).unwrap();
    let with_defaults =
        render_for_workflow_with_reliability(&request, &SystemdReliabilityOptions::default())
            .unwrap();

    assert_eq!(with_defaults, legacy);
    assert!(has_line(&with_defaults, "Type=simple"));
    assert!(has_line(&with_defaults, "Restart=on-failure"));
    assert!(has_line(&with_defaults, "RestartSec=5s"));
    assert!(has_line(&with_defaults, "KillMode=control-group"));
    assert!(!with_defaults.contains("NotifyAccess="));
    assert!(!with_defaults.contains("WatchdogSec="));
    assert!(!with_defaults.contains("StateDirectory="));
    assert!(!with_defaults.contains("RuntimeDirectory="));
    assert!(!with_defaults.contains("StartLimitIntervalSec="));
    assert!(!with_defaults.contains("StartLimitBurst="));
    assert!(!with_defaults.contains("\"--checkpoint\""));
    assert!(!with_defaults.contains("\"--resume\""));
}

#[test]
fn checkpoint_resume_and_state_runtime_directories_wire_into_service() {
    let fixture = Fixture::new(
        "accept tag as text from argument 1\nevery 5 minutes\n  then encode tag as json\n",
        vec!["alpha".to_owned()],
    );
    let checkpoint_dir = fixture.work_dir.join("checkpoints");
    let reliability = SystemdReliabilityOptions {
        checkpoint_dir: Some(checkpoint_dir.clone()),
        state_directory: Some("execute/worker".to_owned()),
        runtime_directory: Some("execute-worker".to_owned()),
        ..Default::default()
    };

    let unit = render_for_workflow_with_reliability(
        &fixture.request(ServiceFormat::Systemd),
        &reliability,
    )
    .unwrap();

    let service_idx = section_index(&unit, "[Service]");
    let install_idx = section_index(&unit, "[Install]");
    let state_idx = line_index(&unit, "StateDirectory=execute/worker");
    let runtime_idx = line_index(&unit, "RuntimeDirectory=execute-worker");
    assert!(service_idx < state_idx && state_idx < install_idx);
    assert!(service_idx < runtime_idx && runtime_idx < install_idx);

    let exec_line = unit
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .expect("ExecStart line");
    let expected_flag_pair = format!(
        "\"--checkpoint\" \"{}\" \"--resume\"",
        checkpoint_dir
            .to_str()
            .unwrap()
            .replace('%', "%%")
            .replace('$', "$$")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    );
    let ckpt_pos = exec_line
        .find(&expected_flag_pair)
        .unwrap_or_else(|| panic!("expected `{expected_flag_pair}` in `{exec_line}`"));
    let workflow_pos = exec_line
        .find(fixture.workflow.file_name().unwrap().to_str().unwrap())
        .expect("workflow path in ExecStart");
    let arg_pos = exec_line
        .find("\"--\" \"alpha\"")
        .expect("program arguments in ExecStart");
    assert!(ckpt_pos < workflow_pos && workflow_pos < arg_pos);
}

#[test]
fn notify_ready_watchdog_and_start_limits_render_in_proper_sections() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let reliability = SystemdReliabilityOptions {
        notify_ready: true,
        watchdog_sec: Some(30),
        start_limit_interval_sec: Some(300),
        start_limit_burst: Some(5),
        ..Default::default()
    };

    let unit = render_for_workflow_with_reliability(
        &fixture.request(ServiceFormat::Systemd),
        &reliability,
    )
    .unwrap();

    let unit_idx = section_index(&unit, "[Unit]");
    let service_idx = section_index(&unit, "[Service]");
    let install_idx = section_index(&unit, "[Install]");

    let interval_idx = line_index(&unit, "StartLimitIntervalSec=300s");
    let burst_idx = line_index(&unit, "StartLimitBurst=5");
    assert!(unit_idx < interval_idx && interval_idx < service_idx);
    assert!(unit_idx < burst_idx && burst_idx < service_idx);

    let type_idx = line_index(&unit, "Type=notify");
    let notify_idx = line_index(&unit, "NotifyAccess=main");
    let watchdog_idx = line_index(&unit, "WatchdogSec=30s");
    let restart_idx = line_index(&unit, "Restart=on-failure");
    assert!(service_idx < type_idx && type_idx < install_idx);
    assert!(service_idx < notify_idx && notify_idx < install_idx);
    assert!(service_idx < watchdog_idx && watchdog_idx < install_idx);
    assert!(service_idx < restart_idx && restart_idx < install_idx);
}

#[test]
fn watchdog_without_notify_ready_keeps_type_simple_and_sets_notify_access() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let reliability = SystemdReliabilityOptions {
        notify_ready: false,
        watchdog_sec: Some(15),
        ..Default::default()
    };

    let unit = render_for_workflow_with_reliability(
        &fixture.request(ServiceFormat::Systemd),
        &reliability,
    )
    .unwrap();

    assert!(has_line(&unit, "Type=simple"));
    assert!(has_line(&unit, "NotifyAccess=main"));
    assert!(has_line(&unit, "WatchdogSec=15s"));
    assert!(has_line(&unit, "Restart=on-failure"));
}

#[test]
fn upper_and_lower_bounds_for_watchdog_and_start_limits_are_accepted() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    for (watchdog, interval, burst) in [
        (1, 1, 1),
        (
            MAX_WATCHDOG_SEC,
            MAX_START_LIMIT_INTERVAL_SEC,
            MAX_START_LIMIT_BURST,
        ),
    ] {
        let reliability = SystemdReliabilityOptions {
            notify_ready: true,
            watchdog_sec: Some(watchdog),
            start_limit_interval_sec: Some(interval),
            start_limit_burst: Some(burst),
            ..Default::default()
        };
        let unit = render_for_workflow_with_reliability(
            &fixture.request(ServiceFormat::Systemd),
            &reliability,
        )
        .unwrap();
        assert!(has_line(&unit, &format!("WatchdogSec={watchdog}s")));
        assert!(has_line(
            &unit,
            &format!("StartLimitIntervalSec={interval}s")
        ));
        assert!(has_line(&unit, &format!("StartLimitBurst={burst}")));
    }
}

#[test]
fn reliability_composes_with_hardening_modes() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let registry = Registry::default();
    let reliability = SystemdReliabilityOptions {
        checkpoint_dir: Some(fixture.work_dir.join("ckpt")),
        state_directory: Some("execute-worker".to_owned()),
        notify_ready: true,
        watchdog_sec: Some(20),
        ..Default::default()
    };

    let baseline = render_for_workflow_with_hardening_and_reliability(
        &fixture.request(ServiceFormat::Systemd),
        &registry,
        HardeningMode::Baseline,
        &reliability,
    )
    .unwrap();
    assert!(has_line(&baseline, "Type=notify"));
    assert!(has_line(&baseline, "NotifyAccess=main"));
    assert!(has_line(&baseline, "WatchdogSec=20s"));
    assert!(has_line(&baseline, "StateDirectory=execute-worker"));
    assert!(has_line(&baseline, "PrivateTmp=yes"));
    assert!(baseline.contains("\"--checkpoint\""));
    assert!(baseline.contains("\"--resume\""));

    let off = render_for_workflow_with_hardening_and_reliability(
        &fixture.request(ServiceFormat::Systemd),
        &registry,
        HardeningMode::Off,
        &reliability,
    )
    .unwrap();
    assert!(has_line(&off, "Type=notify"));
    assert!(has_line(&off, "WatchdogSec=20s"));
    assert!(!off.contains("PrivateTmp=yes"));
}

#[cfg(unix)]
#[test]
fn checkpoint_dir_special_characters_are_escaped_in_exec_start() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let reliability = SystemdReliabilityOptions {
        checkpoint_dir: Some(PathBuf::from("/var/lib/execute/my ckpt$1%2\"3\\4")),
        ..Default::default()
    };

    let unit = render_for_workflow_with_reliability(
        &fixture.request(ServiceFormat::Systemd),
        &reliability,
    )
    .unwrap();
    let exec_line = unit
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .expect("ExecStart line");
    assert!(
        exec_line
            .contains("\"--checkpoint\" \"/var/lib/execute/my ckpt$$1%%2\\\"3\\\\4\" \"--resume\""),
        "unexpected ExecStart escaping: {exec_line}"
    );
}

#[test]
fn systemd_timer_allows_directories_and_rejects_daemon_only_options() {
    let fixture = Fixture::new(
        "on schedule \"*/5 * * * *\"\n  then encode \"heartbeat\" as json\n",
        Vec::new(),
    );
    let request = fixture.request(ServiceFormat::SystemdTimer);

    let legacy = render_for_workflow(&request).unwrap();
    let with_defaults =
        render_for_workflow_with_reliability(&request, &SystemdReliabilityOptions::default())
            .unwrap();
    assert_eq!(with_defaults, legacy);

    let dirs = SystemdReliabilityOptions {
        state_directory: Some("execute-timer".to_owned()),
        runtime_directory: Some("execute-timer-rt".to_owned()),
        ..Default::default()
    };
    let rendered = render_for_workflow_with_reliability(&request, &dirs).unwrap();
    assert!(has_line(&rendered, "Type=oneshot"));
    assert!(has_line(&rendered, "StateDirectory=execute-timer"));
    assert!(has_line(&rendered, "RuntimeDirectory=execute-timer-rt"));

    let unsupported = [
        SystemdReliabilityOptions {
            checkpoint_dir: Some(fixture.work_dir.join("ckpt")),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            notify_ready: true,
            ..Default::default()
        },
        SystemdReliabilityOptions {
            watchdog_sec: Some(10),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            start_limit_interval_sec: Some(60),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            start_limit_burst: Some(3),
            ..Default::default()
        },
    ];
    for options in unsupported {
        assert!(
            render_for_workflow_with_reliability(&request, &options).is_err(),
            "expected systemd-timer to reject {options:?}"
        );
    }
}

#[test]
fn launchd_rejects_systemd_reliability_options() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let request = fixture.request(ServiceFormat::Launchd);
    let options = [
        SystemdReliabilityOptions {
            checkpoint_dir: Some(fixture.work_dir.join("ckpt")),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            state_directory: Some("execute-worker".to_owned()),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            runtime_directory: Some("execute-worker".to_owned()),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            notify_ready: true,
            ..Default::default()
        },
        SystemdReliabilityOptions {
            watchdog_sec: Some(15),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            start_limit_interval_sec: Some(60),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            start_limit_burst: Some(3),
            ..Default::default()
        },
    ];
    for option in options {
        assert!(
            render_for_workflow_with_reliability(&request, &option).is_err(),
            "expected launchd to reject {option:?}"
        );
    }
}

#[test]
fn invalid_checkpoint_directories_and_injections_are_refused() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let request = fixture.request(ServiceFormat::Systemd);
    let injected = fixture.work_dir.join("ckpt\nExecStart=/bin/sh");
    let carriage = fixture.work_dir.join("ckpt\rbad");
    let nul = fixture.work_dir.join("ckpt\0bad");
    let traversal = fixture.work_dir.join("ckpt/../escape");

    for bad_path in [
        PathBuf::from(""),
        PathBuf::from("relative/ckpt"),
        PathBuf::from("./ckpt"),
        PathBuf::from("../escape"),
        traversal,
        injected,
        carriage,
        nul,
    ] {
        let options = SystemdReliabilityOptions {
            checkpoint_dir: Some(bad_path.clone()),
            ..Default::default()
        };
        assert!(
            render_for_workflow_with_reliability(&request, &options).is_err(),
            "expected checkpoint_dir `{}` to be rejected",
            bad_path.display()
        );
    }
}

#[test]
fn invalid_state_and_runtime_directory_names_are_refused() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let request = fixture.request(ServiceFormat::Systemd);
    let too_long = "a".repeat(256);
    let bad_names = [
        "",
        too_long.as_str(),
        "/etc/passwd",
        "execute/",
        "execute//worker",
        ".",
        "..",
        ".hidden",
        "execute/../escape",
        "execute/.hidden",
        "-leading-dash",
        "execute/-dash",
        "two words",
        "worker\nExecStart=/bin/sh",
        "worker\tname",
        "%h/state",
        "$HOME/state",
        "worker;id",
        "worker\\sub",
        "worker\"quote",
    ];
    for name in bad_names {
        let state_opts = SystemdReliabilityOptions {
            state_directory: Some(name.to_owned()),
            ..Default::default()
        };
        assert!(
            render_for_workflow_with_reliability(&request, &state_opts).is_err(),
            "expected StateDirectory `{name:?}` to be rejected"
        );
        let runtime_opts = SystemdReliabilityOptions {
            runtime_directory: Some(name.to_owned()),
            ..Default::default()
        };
        assert!(
            render_for_workflow_with_reliability(&request, &runtime_opts).is_err(),
            "expected RuntimeDirectory `{name:?}` to be rejected"
        );
    }
}

#[test]
fn invalid_watchdog_and_start_limit_bounds_are_refused() {
    let fixture = Fixture::new(CRON_WORKFLOW, Vec::new());
    let request = fixture.request(ServiceFormat::Systemd);

    for bad in [
        SystemdReliabilityOptions {
            watchdog_sec: Some(0),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            watchdog_sec: Some(MAX_WATCHDOG_SEC + 1),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            start_limit_interval_sec: Some(0),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            start_limit_interval_sec: Some(MAX_START_LIMIT_INTERVAL_SEC + 1),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            start_limit_burst: Some(0),
            ..Default::default()
        },
        SystemdReliabilityOptions {
            start_limit_burst: Some(MAX_START_LIMIT_BURST + 1),
            ..Default::default()
        },
    ] {
        assert!(
            render_for_workflow_with_reliability(&request, &bad).is_err(),
            "expected bounds failure for {bad:?}"
        );
    }
}

#[test]
fn sd_notify_socket_rejects_invalid_paths_and_payloads() {
    for bad_socket in [
        "",
        "relative/notify.sock",
        "@",
        "/tmp/notify\0.sock",
        "/tmp/notify\n.sock",
        "@bad\0name",
    ] {
        assert!(
            sd_notify_socket(bad_socket, NotifyState::Ready.as_payload()).is_err(),
            "expected socket `{bad_socket:?}` to be rejected"
        );
    }

    for bad_payload in ["", "READY=1\0EXTRA"] {
        assert!(
            sd_notify_socket("/tmp/unused-issue-566.sock", bad_payload).is_err(),
            "expected payload `{bad_payload:?}` to be rejected"
        );
    }
}

#[cfg(unix)]
#[test]
fn sd_notify_delivers_ready_watchdog_stopping_and_status_over_temp_socket() {
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let sock_path = dir.path().join("notify.sock");
    let server = UnixDatagram::bind(&sock_path).unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let sock_str = sock_path.to_str().unwrap();

    for (state, expected) in [
        (NotifyState::Ready, "READY=1"),
        (NotifyState::Watchdog, "WATCHDOG=1"),
        (NotifyState::Stopping, "STOPPING=1"),
    ] {
        sd_notify_socket(sock_str, state.as_payload()).unwrap();
        let mut buf = [0u8; 128];
        let len = server.recv(&mut buf).unwrap();
        assert_eq!(std::str::from_utf8(&buf[..len]).unwrap(), expected);
    }

    let multiline = "STATUS=processing batch 7\nREADY=1";
    sd_notify_socket(sock_str, multiline).unwrap();
    let mut buf = [0u8; 128];
    let len = server.recv(&mut buf).unwrap();
    assert_eq!(std::str::from_utf8(&buf[..len]).unwrap(), multiline);
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn sd_notify_delivers_over_linux_abstract_socket() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    use std::time::Duration;

    let name = format!("execute-issue-566-{}", std::process::id());
    let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let server = UnixDatagram::bind_addr(&addr).unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    sd_notify_socket(&format!("@{name}"), NotifyState::Ready.as_payload()).unwrap();
    let mut buf = [0u8; 64];
    let len = server.recv(&mut buf).unwrap();
    assert_eq!(std::str::from_utf8(&buf[..len]).unwrap(), "READY=1");
}
