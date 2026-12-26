//! Issue #347: process-owned logind inhibitor registry, RAII/SIGKILL descriptor
//! release, `inhibit.*` applet contracts, and `explain` summary integration.

use flow::agent::explain::{explain_json, explain_json_v1};
use flow::agent::gate::effect_category;
use flow::applets::execute_in_cwd;
use flow::ast::{Connection, StepKind, Value as AstValue};
use flow::contracts::AppletBackend;
use flow::manifest::Registry;
use flow::parser::parse;
use flow::runtime::inhibit::{
    validate_label, validate_mode, validate_what, InhibitMode, InhibitorRegistry,
};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

fn ast_to_json(value: &AstValue) -> Value {
    match value {
        AstValue::String(s) => Value::String(s.clone()),
        AstValue::Integer(n) => Value::from(*n),
        AstValue::Number(n) => Value::Number(n.clone()),
        AstValue::Bool(b) => Value::Bool(*b),
        AstValue::Null => Value::Null,
        AstValue::List(items) => Value::Array(items.iter().map(ast_to_json).collect()),
        AstValue::Record(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), ast_to_json(v)))
                .collect(),
        ),
        AstValue::Reference(name) => panic!("unexpected reference {name:?} in manifest example"),
    }
}

fn load_inhibit_manifests() -> Registry {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let files = [
        "core.inhibit_acquire.json",
        "core.inhibit_release.json",
        "core.inhibit_list.json",
    ];
    let sources: Vec<String> = files
        .iter()
        .map(|file| fs::read_to_string(manifest_dir.join(file)).unwrap())
        .collect();
    Registry::from_sources(&sources).expect("all 3 inhibit manifests must validate")
}

#[test]
fn registry_acquire_list_release_lifecycle() {
    let registry = InhibitorRegistry::new();
    assert_eq!(registry.active_count(), 0);
    assert!(registry.list().is_empty());

    let first = registry
        .acquire_dry_run(
            &["sleep", "idle", "sleep"],
            "execute",
            "update running",
            InhibitMode::Block,
        )
        .expect("acquire first");
    assert_eq!(first.id, "inhibit-1");
    assert_eq!(first.what, vec!["sleep", "idle"]);
    assert_eq!(first.who, "execute");
    assert_eq!(first.why, "update running");
    assert_eq!(first.mode, InhibitMode::Block);
    assert_eq!(first.backend, "dry_run");
    assert!(first.dry_run);
    assert_eq!(
        first.argv,
        vec![
            "systemd-inhibit",
            "--what=sleep:idle",
            "--who=execute",
            "--why=update running",
            "--mode=block",
            "--",
            "sleep",
            "infinity",
        ]
    );

    let second = registry
        .acquire_dry_run(
            &["handle-lid-switch"],
            "omarchy",
            "lid lock",
            InhibitMode::Delay,
        )
        .expect("acquire second");
    assert_eq!(second.id, "inhibit-2");
    assert_eq!(registry.active_count(), 2);
    assert!(registry.is_active(&first.id));
    assert!(registry.is_active(&second.id));

    let listed = registry.list();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, "inhibit-1");
    assert_eq!(listed[1].id, "inhibit-2");

    assert!(registry.release(&first.id));
    assert!(!registry.release(&first.id), "second release is idempotent");
    assert!(!registry.is_active(&first.id));
    assert_eq!(registry.active_count(), 1);
    assert_eq!(registry.list()[0].id, "inhibit-2");

    registry.clear();
    assert_eq!(registry.active_count(), 0);
    assert!(registry.list().is_empty());
}

#[test]
fn registry_rejects_invalid_what_mode_and_labels() {
    let registry = InhibitorRegistry::new();

    assert!(validate_what(&[]).is_err());
    for bad in ["suspend", "lid", "sleep:idle", "", "Sleep", "reboot"] {
        assert!(validate_what(&[bad]).is_err(), "`{bad}` must be rejected");
        assert!(
            registry
                .acquire_dry_run(&[bad], "execute", "test", InhibitMode::Block)
                .is_err(),
            "`{bad}` must be rejected by acquire"
        );
    }
    assert!(validate_what(&["sleep", "reboot"]).is_err());

    for valid in ["sleep", "idle", "handle-lid-switch", "shutdown"] {
        assert_eq!(validate_what(&[valid]).unwrap(), vec![valid]);
    }

    assert_eq!(validate_mode("block").unwrap(), InhibitMode::Block);
    assert_eq!(validate_mode("delay").unwrap(), InhibitMode::Delay);
    for bad in ["", "Block", "allow", "hold"] {
        assert!(validate_mode(bad).is_err(), "`{bad}` must be rejected");
    }

    for bad in ["", "   ", "line\nbreak", "nul\0byte", "esc\x1bseq"] {
        assert!(validate_label("who", bad).is_err(), "{bad:?}");
        assert!(validate_label("why", bad).is_err(), "{bad:?}");
        assert!(
            registry
                .acquire_dry_run(&["sleep"], bad, "ok", InhibitMode::Block)
                .is_err(),
            "bad who {bad:?}"
        );
        assert!(
            registry
                .acquire_dry_run(&["sleep"], "ok", bad, InhibitMode::Block)
                .is_err(),
            "bad why {bad:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn raii_release_and_registry_drop_close_held_fd() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    // Explicit release closes the descriptor immediately.
    let (mut peer, held_end) = UnixStream::pair().expect("socket pair");
    peer.set_read_timeout(Some(Duration::from_millis(50)))
        .expect("read timeout");
    let fd: OwnedFd = held_end.into();
    let registry = InhibitorRegistry::new();
    let info = registry
        .acquire_with_fd(
            &["sleep", "idle"],
            "execute",
            "raii test",
            InhibitMode::Block,
            fd,
        )
        .expect("acquire with fd");
    assert_eq!(info.backend, "fd");
    assert!(!info.dry_run);

    let mut buf = [0u8; 8];
    let before = peer
        .read(&mut buf)
        .expect_err("peer must stay open while held");
    assert!(
        matches!(
            before.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "unexpected error while held: {before}"
    );

    assert!(registry.release(&info.id));
    assert_eq!(
        peer.read(&mut buf).expect("read after release"),
        0,
        "releasing the handle must close the fd and produce EOF"
    );

    // Dropping the registry itself closes all remaining descriptors.
    let (mut peer2, held_end2) = UnixStream::pair().expect("second socket pair");
    peer2
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("read timeout");
    let fd2: OwnedFd = held_end2.into();
    let scoped = InhibitorRegistry::new();
    let _info2 = scoped
        .acquire_with_fd(
            &["shutdown"],
            "execute",
            "drop test",
            InhibitMode::Delay,
            fd2,
        )
        .expect("acquire with fd2");
    drop(scoped);
    assert_eq!(
        peer2.read(&mut buf).expect("read after registry drop"),
        0,
        "dropping InhibitorRegistry must close held fds immediately"
    );
}

#[cfg(unix)]
#[test]
fn unix_sigkill_child_helper() {
    let Some(sock_path) = std::env::var_os("EXECUTE_347_SIGKILL_SOCK") else {
        return;
    };
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let stream = UnixStream::connect(sock_path).expect("connect test socket");
    let fd: OwnedFd = stream.into();
    let _registry = InhibitorRegistry::new();
    let _held = _registry
        .acquire_with_fd(
            &["sleep", "idle"],
            "execute",
            "sigkill release test",
            InhibitMode::Block,
            fd,
        )
        .expect("acquire fd in child");
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(b"held\n").expect("write ready");
    stdout.flush().expect("flush ready");
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[cfg(unix)]
#[test]
fn unix_sigkill_releases_held_inhibitor_fd_immediately() {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let temp = tempfile::tempdir().expect("tempdir");
    let sock_path = temp.path().join("inhibit.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind unix listener");

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args(["--exact", "unix_sigkill_child_helper", "--nocapture"])
        .env("EXECUTE_347_SIGKILL_SOCK", &sock_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn sigkill helper");

    let (mut peer, _) = listener.accept().expect("accept child fd connection");
    peer.set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set read timeout");

    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut saw_held = false;
    while reader.read_line(&mut line).expect("read ready line") > 0 {
        if line == "held\n" {
            saw_held = true;
            break;
        }
        line.clear();
    }
    assert!(saw_held, "child never printed held readiness line");

    let mut buf = [0u8; 8];
    let while_alive = peer
        .read(&mut buf)
        .expect_err("fd must stay open while alive");
    assert!(
        matches!(
            while_alive.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "unexpected error before SIGKILL: {while_alive}"
    );

    child.kill().expect("SIGKILL child");
    child.wait().expect("reap killed child");

    assert_eq!(
        peer.read(&mut buf).expect("read after SIGKILL"),
        0,
        "kernel must close inhibitor fd immediately on SIGKILL"
    );
}

#[test]
fn inhibit_manifests_validate_and_match_dry_run_examples() {
    let registry = load_inhibit_manifests();
    assert_eq!(registry.manifests().unwrap().len(), 3);

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let files = [
        "core.inhibit_acquire.json",
        "core.inhibit_release.json",
        "core.inhibit_list.json",
    ];
    let raw_by_name: std::collections::BTreeMap<String, Value> = files
        .iter()
        .map(|file| {
            let text = fs::read_to_string(manifest_dir.join(file)).unwrap();
            let raw: Value = serde_json::from_str(&text).unwrap();
            (raw["name"].as_str().unwrap().to_owned(), raw)
        })
        .collect();

    let mut seen_phrases = BTreeSet::new();
    for manifest in registry.manifests().unwrap() {
        assert_eq!(manifest.execution_backend(), AppletBackend::InProcess);
        let contract = manifest.execution_contract().unwrap();
        for effect in &contract.effects {
            assert_ne!(
                effect_category(effect),
                "undeclared",
                "{}: effect {effect:?} must be placed in EXPLICIT_EFFECTS",
                manifest.name
            );
            assert!(
                contract.capabilities.contains(effect),
                "{}: effect {effect:?} must be a subset of capabilities",
                manifest.name
            );
        }

        assert!(!manifest.phrases.is_empty(), "{}", manifest.name);
        for phrase in &manifest.phrases {
            assert!(
                seen_phrases.insert(phrase.as_str()),
                "duplicate phrase {phrase:?} in {}",
                manifest.name
            );
        }

        let contract_json = manifest.contract();
        let params = contract_json["parameters_schema"]["properties"]
            .as_object()
            .unwrap();
        let raw_manifest = &raw_by_name[&manifest.name];
        let raw_params = raw_manifest["parameters"].as_object().unwrap();
        let port_inputs = raw_manifest["contract"]["ports"]["inputs"]
            .as_object()
            .unwrap();
        assert_eq!(
            raw_params.keys().collect::<BTreeSet<_>>(),
            port_inputs.keys().collect::<BTreeSet<_>>(),
            "{}: parameters must match contract.ports.inputs 1:1",
            manifest.name
        );
        for (param_name, spec) in params {
            assert!(
                spec["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "{}.{param_name} must have a non-empty description",
                manifest.name
            );
        }

        let mut output_schema = raw_manifest["contract"]["output"].clone();
        if let Some(obj) = output_schema.as_object_mut() {
            obj.remove("encoding");
        }
        assert_eq!(
            output_schema, raw_manifest["contract"]["ports"]["outputs"]["value"]["schema"],
            "{}: contract.output and ports.outputs.value.schema must match",
            manifest.name
        );

        assert_eq!(manifest.examples.len(), 1, "{}", manifest.name);
        let example = &manifest.examples[0];
        let parsed = parse(&example.program)
            .unwrap_or_else(|e| panic!("{}: example failed to parse: {e:#}", manifest.name));
        let [step] = parsed.steps.as_slice() else {
            panic!("{}: expected single step in example", manifest.name);
        };
        let StepKind::Invoke {
            call: invocation,
            connection: Connection::Start,
        } = &step.kind
        else {
            panic!("{}: expected direct invocation", manifest.name);
        };
        let resolved = registry.resolve_call(invocation).unwrap();
        assert_eq!(resolved.name, manifest.name);
        resolved
            .validate(invocation)
            .unwrap_or_else(|e| panic!("{}: example failed validation: {e:#}", manifest.name));
        let args: Map<String, Value> = invocation
            .parameters
            .iter()
            .map(|(k, v)| (k.clone(), ast_to_json(v)))
            .collect();
        assert_eq!(
            args.get("dry_run"),
            Some(&Value::Bool(true)),
            "{}: example must use dry_run: true",
            manifest.name
        );
        let temp = tempfile::tempdir().unwrap();
        let actual = execute_in_cwd(&invocation.operation, &args, b"", temp.path()).unwrap();
        assert_eq!(actual, example.expected_output, "{}", manifest.name);
    }
}

#[test]
fn explain_emits_inhibitors_only_when_present() {
    let registry = load_inhibit_manifests();

    // Plain program keeps default explain.v1/explain.v2 shape with no inhibitor keys.
    let plain_prog = parse("run \"echo\" with arguments [\"ok\"]\n").expect("parse plain");
    let plain_v2 = explain_json(&plain_prog, &registry, "plain.program").expect("explain v2");
    assert!(plain_v2.get("inhibitors").is_none());
    assert!(plain_v2["summary"].get("inhibitors").is_none());
    assert!(plain_v2["steps"][0].get("inhibit").is_none());

    let plain_v1 = explain_json_v1(&plain_prog, &registry, "plain.program").expect("explain v1");
    assert!(plain_v1.get("inhibitors").is_none());
    assert!(plain_v1["summary"].get("inhibitors").is_none());

    // Program with inhibitor steps reports summary count, actions, what, why, who, and mode.
    let prog = parse(
        "run inhibit.acquire with what [\"sleep\", \"idle\"] and who \"omarchy\" and why \"update running\" and dry_run true\n\
         run inhibit.list with dry_run true\n\
         run inhibit.release with id \"inhibit-1\" and dry_run true\n",
    )
    .expect("parse inhibit program");
    let plan = explain_json(&prog, &registry, "update.program").expect("explain inhibit program");
    assert_eq!(plan["summary"]["inhibitors"], 3);

    let steps = plan["steps"].as_array().expect("steps array");
    assert_eq!(steps[0]["inhibit"], "acquire");
    assert_eq!(steps[1]["inhibit"], "list");
    assert_eq!(steps[2]["inhibit"], "release");

    let inhibitors = plan["inhibitors"].as_array().expect("inhibitors array");
    assert_eq!(inhibitors.len(), 3);
    assert_eq!(inhibitors[0]["action"], "acquire");
    assert_eq!(inhibitors[0]["what"], serde_json::json!(["sleep", "idle"]));
    assert_eq!(inhibitors[0]["who"], "omarchy");
    assert_eq!(inhibitors[0]["why"], "update running");
    assert_eq!(inhibitors[0]["mode"], "block");
    assert_eq!(inhibitors[1]["action"], "list");
    assert_eq!(inhibitors[2]["action"], "release");
}
