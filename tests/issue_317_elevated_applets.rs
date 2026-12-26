//! Integration tests for issue #317: elevated applet helper (`--elevated` / `elevated-applet`),
//! `O_NOFOLLOW` symlink refusal, `sudo`/`pkexec` transports and polkit `.policy` XML generation,
//! optional `owner`/`group` on `fs.ensure_file` and `fs.ensure_dir`, and `explain --json` surfacing.

use flow::agent::explain::{attach_elevated_calls, explain_json, explain_json_v1};
use flow::applets::execute_in_cwd;
use flow::manifest::Registry;
use flow::parser::parse;
use flow::privilege::elevated::{
    audit_record, authorize_elevated, encode_request, pkexec_call, polkit_policy_xml,
    transport_command, validate_and_verify_elevated, verify_no_follow_at, ElevatedRequest,
    ElevationError, ElevationPolicy, ElevationTransport, PathRefusal, Refusal, RequestError,
    TargetKind, ALLOWED_APPLETS, ELEVATED_FLAG, HELPER_SUBCOMMAND, POLKIT_ACTION_ID, PROTOCOL,
    VERSION,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn json_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("expected JSON object")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn own_uid(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).expect("metadata").uid()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}

fn own_gid(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).expect("metadata").gid()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}

fn run_applet_bin(args: &[&str], stdin_bytes: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_execute-applet"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn execute-applet");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_bytes);
    }
    child.wait_with_output().expect("wait execute-applet")
}

// --- Elevated request validation & policy ---

#[test]
fn elevated_validation_accepts_allowed_request_and_verifies_on_disk() {
    let root = tempfile::tempdir().unwrap();
    let owner = own_uid(root.path());
    let dir = root.path().join("etc/sudoers.d");
    fs::create_dir_all(&dir).unwrap();
    let policy = ElevationPolicy::new(["/etc/sudoers.d/**"]).unwrap();

    let request = ElevatedRequest::new(
        "fs.ensure_file",
        json_map(json!({
            "path": "/etc/sudoers.d/omarchy-dev",
            "content": "Defaults:dev !requiretty\n",
            "mode": "0440"
        })),
    )
    .unwrap();
    let bytes = encode_request(&request).unwrap();
    let authorized =
        validate_and_verify_elevated(&bytes, &policy, root.path(), owner).expect("valid");
    assert_eq!(authorized.applet(), "fs.ensure_file");
}

#[test]
fn elevated_validation_rejects_bad_envelopes_unlisted_applets_and_out_of_policy_paths() {
    let root = tempfile::tempdir().unwrap();
    let owner = own_uid(root.path());
    let policy = ElevationPolicy::new(["/etc/sudoers.d/**"]).unwrap();

    let wrong_protocol = json!({
        "protocol": "execute.elevated_applet/999",
        "version": VERSION,
        "applet": "fs.ensure_dir",
        "arguments": {"path": "/etc/sudoers.d/sub"}
    })
    .to_string();
    assert!(matches!(
        validate_and_verify_elevated(wrong_protocol.as_bytes(), &policy, root.path(), owner),
        Err(ElevationError::Request(RequestError::WrongProtocol { .. }))
    ));

    let extra_field = json!({
        "protocol": PROTOCOL,
        "version": VERSION,
        "applet": "fs.ensure_dir",
        "arguments": {"path": "/etc/sudoers.d/sub"},
        "extra": true
    })
    .to_string();
    assert!(matches!(
        validate_and_verify_elevated(extra_field.as_bytes(), &policy, root.path(), owner),
        Err(ElevationError::Request(RequestError::Malformed { .. }))
    ));

    let dup_arg = r#"{"protocol":"execute.elevated_applet/1","version":1,"applet":"fs.ensure_dir","arguments":{"path":"/etc/sudoers.d/a","path":"/etc/passwd"}}"#;
    assert!(matches!(
        validate_and_verify_elevated(dup_arg.as_bytes(), &policy, root.path(), owner),
        Err(ElevationError::Request(RequestError::Malformed { .. }))
    ));

    let unlisted = ElevatedRequest::new(
        "http.get",
        json_map(json!({"url": "https://example.invalid"})),
    )
    .unwrap();
    assert!(matches!(
        validate_and_verify_elevated(&encode_request(&unlisted).unwrap(), &policy, root.path(), owner),
        Err(ElevationError::Refusal(Refusal::AppletNotAllowed { applet })) if applet == "http.get"
    ));

    let outside = ElevatedRequest::new(
        "fs.ensure_file",
        json_map(json!({"path": "/etc/passwd", "content": "nope\n"})),
    )
    .unwrap();
    assert!(matches!(
        validate_and_verify_elevated(
            &encode_request(&outside).unwrap(),
            &policy,
            root.path(),
            owner
        ),
        Err(ElevationError::Refusal(Refusal::Path {
            reason: PathRefusal::NotAllowedByPolicy,
            ..
        }))
    ));
}

// --- O_NOFOLLOW symlink refusal ---

#[cfg(unix)]
#[test]
fn elevated_verify_and_open_write_refuse_symlink_target_and_symlink_parent() {
    let root = tempfile::tempdir().unwrap();
    let owner = own_uid(root.path());
    let etc = root.path().join("etc");
    let sudoers = etc.join("sudoers.d");
    let real_dir = root.path().join("real");
    fs::create_dir_all(&sudoers).unwrap();
    fs::create_dir_all(&real_dir).unwrap();
    fs::write(real_dir.join("target"), b"secret").unwrap();

    // Symlinked final target (live and dangling).
    std::os::unix::fs::symlink(real_dir.join("target"), sudoers.join("live-link")).unwrap();
    std::os::unix::fs::symlink(real_dir.join("missing"), sudoers.join("dangling-link")).unwrap();
    // Symlinked parent directory.
    std::os::unix::fs::symlink(&real_dir, etc.join("linked-dir")).unwrap();

    let policy = ElevationPolicy::new(["/etc/**"]).unwrap();

    assert_eq!(
        verify_no_follow_at(
            root.path(),
            "/etc/sudoers.d/live-link",
            &policy,
            TargetKind::RegularFile,
            owner
        ),
        Err(PathRefusal::SymbolicLinkTarget)
    );
    assert_eq!(
        verify_no_follow_at(
            root.path(),
            "/etc/sudoers.d/dangling-link",
            &policy,
            TargetKind::RegularFile,
            owner
        ),
        Err(PathRefusal::SymbolicLinkTarget)
    );
    assert_eq!(
        verify_no_follow_at(
            root.path(),
            "/etc/linked-dir/target",
            &policy,
            TargetKind::RegularFile,
            owner
        ),
        Err(PathRefusal::SymbolicLinkInParent)
    );

    // Direct O_NOFOLLOW write helper refuses symlinks and writes plain files cleanly.
    assert_eq!(
        flow::privilege::elevated::open_write_nofollow(
            root.path(),
            "/etc/sudoers.d/live-link",
            &policy,
            owner,
            0o640
        )
        .unwrap_err(),
        PathRefusal::SymbolicLinkTarget
    );
    assert_eq!(
        flow::privilege::elevated::open_write_nofollow(
            root.path(),
            "/etc/linked-dir/new",
            &policy,
            owner,
            0o640
        )
        .unwrap_err(),
        PathRefusal::SymbolicLinkInParent
    );
    let mut created = flow::privilege::elevated::open_write_nofollow(
        root.path(),
        "/etc/sudoers.d/plain",
        &policy,
        owner,
        0o640,
    )
    .expect("plain file opens without following symlinks");
    created.write_all(b"ok\n").unwrap();
    assert_eq!(fs::read_to_string(sudoers.join("plain")).unwrap(), "ok\n");
}

// --- sudo / pkexec transports and polkit XML ---

#[test]
fn sudo_and_pkexec_transports_send_request_on_stdin_only() {
    let policy = ElevationPolicy::new(["/etc/sudoers.d/**"]).unwrap();
    let req = ElevatedRequest::new(
        "fs.ensure_file",
        json_map(json!({
            "path": "/etc/sudoers.d/dev",
            "content": "TOP-SECRET-CONTENT\n",
            "mode": "0440"
        })),
    )
    .unwrap();
    let authorized = authorize_elevated(&req, &policy).unwrap();
    let helper = "/usr/libexec/execute/execute-applet";

    let sudo_cmd = transport_command(ElevationTransport::Sudo, helper, &authorized).unwrap();
    assert_eq!(sudo_cmd.transport, ElevationTransport::Sudo);
    assert_eq!(
        sudo_cmd.argv,
        vec!["sudo", "-n", "--", helper, ELEVATED_FLAG]
    );
    assert!(sudo_cmd
        .argv
        .iter()
        .all(|arg| !arg.to_string_lossy().contains("TOP-SECRET")));
    assert_eq!(sudo_cmd.stdin, encode_request(&req).unwrap());

    let pkexec_cmd = pkexec_call(helper, &authorized).unwrap();
    assert_eq!(pkexec_cmd.transport, ElevationTransport::Pkexec);
    assert_eq!(pkexec_cmd.argv, vec!["pkexec", helper, ELEVATED_FLAG]);
    assert!(pkexec_cmd
        .argv
        .iter()
        .all(|arg| !arg.to_string_lossy().contains("TOP-SECRET")));
    assert_eq!(pkexec_cmd.stdin, encode_request(&req).unwrap());

    assert_eq!(
        ElevationTransport::parse("sudo"),
        Some(ElevationTransport::Sudo)
    );
    assert_eq!(
        ElevationTransport::parse("pkexec"),
        Some(ElevationTransport::Pkexec)
    );
    assert_eq!(ElevationTransport::parse("doas"), None);
    assert!(pkexec_call("execute-applet", &authorized).is_err());
}

#[test]
fn polkit_policy_xml_pins_helper_and_lists_all_allowed_applets() {
    let helper = "/usr/libexec/execute/execute-applet";
    let xml = polkit_policy_xml(helper).unwrap();
    assert!(xml.contains("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(xml.contains(&format!("<action id=\"{POLKIT_ACTION_ID}\">")));
    assert!(xml.contains(&format!(
        "<annotate key=\"org.freedesktop.policykit.exec.path\">{helper}</annotate>"
    )));
    assert!(
        xml.contains("<annotate key=\"org.freedesktop.policykit.exec.allow_gui\">false</annotate>")
    );
    for spec in ALLOWED_APPLETS {
        assert!(
            xml.contains(spec.name),
            "polkit policy XML must list allow-listed applet {}",
            spec.name
        );
    }

    assert!(polkit_policy_xml("relative/execute-applet").is_err());
    assert!(polkit_policy_xml("/usr/../bin/execute-applet").is_err());
    let escaped = polkit_policy_xml("/usr/libexec/exec&<\"'>/execute-applet").unwrap();
    assert!(escaped.contains("exec&amp;&lt;&quot;&apos;&gt;/execute-applet"));
}

// --- execute-applet --elevated CLI ---

#[test]
fn execute_applet_elevated_cli_enforces_envelope_allowlist_policy_and_flags() {
    // Unknown flag (including --root) must be refused.
    let bad_flag = run_applet_bin(&["--elevated", "--root", "/tmp"], b"{}");
    assert_eq!(bad_flag.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_flag.stderr).contains("unexpected elevated flag"));

    // Empty policy is fail-closed.
    let req = ElevatedRequest::new(
        "fs.ensure_file",
        json_map(json!({"path": "/etc/sudoers.d/test", "content": "x\n"})),
    )
    .unwrap();
    let denied_empty = run_applet_bin(&["--elevated"], &encode_request(&req).unwrap());
    assert_eq!(denied_empty.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&denied_empty.stderr).contains("elevated_refused"));

    // Unlisted applet is refused even with --allow-path.
    let unlisted =
        ElevatedRequest::new("fs.read", json_map(json!({"path": "/etc/sudoers.d/test"}))).unwrap();
    let denied_unlisted = run_applet_bin(
        &[HELPER_SUBCOMMAND, "--allow-path", "/etc/sudoers.d/**"],
        &encode_request(&unlisted).unwrap(),
    );
    assert_eq!(denied_unlisted.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&denied_unlisted.stderr)
        .contains("not on the elevation allow-list"));

    // Out-of-policy path is refused.
    let outside = ElevatedRequest::new(
        "fs.ensure_file",
        json_map(json!({"path": "/etc/shadow", "content": "x\n"})),
    )
    .unwrap();
    let denied_outside = run_applet_bin(
        &["--elevated", "--allow-path", "/etc/sudoers.d/**"],
        &encode_request(&outside).unwrap(),
    );
    assert_eq!(denied_outside.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&denied_outside.stderr).contains("no path pattern in the policy")
    );

    // Malformed envelope is refused.
    let bad_json = run_applet_bin(
        &["--elevated", "--allow-path", "/etc/**"],
        br#"{"not":"valid"}"#,
    );
    assert_eq!(bad_json.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_json.stderr).contains("invalid_request"));
}

// --- owner / group on fs.ensure_file and fs.ensure_dir ---

#[test]
fn ensure_file_and_dir_preserve_json_contract_when_owner_group_omitted() {
    let dir = tempfile::tempdir().unwrap();
    let file_out = execute_in_cwd(
        "fs.ensure_file",
        &json_map(json!({"path": "plain.txt", "content": "hello\n"})),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        file_out,
        json!({"changed": true, "path": "plain.txt", "mode_applied": false})
    );
    let dir_out = execute_in_cwd(
        "fs.ensure_dir",
        &json_map(json!({"path": "sub"})),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        dir_out,
        json!({"changed": true, "path": "sub", "mode_applied": false})
    );
}

#[cfg(unix)]
#[test]
fn ensure_file_and_dir_support_numeric_and_named_owner_and_group_idempotently() {
    let dir = tempfile::tempdir().unwrap();
    let uid = own_uid(dir.path());
    let gid = own_gid(dir.path());
    let root_name = "root";

    // Creating with caller's own numeric uid/gid succeeds and reports owner_applied/group_applied.
    let created_file = execute_in_cwd(
        "fs.ensure_file",
        &json_map(json!({
            "path": "owned.txt",
            "content": "data\n",
            "mode": "0640",
            "owner": uid.to_string(),
            "group": gid
        })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(created_file["changed"], true);
    assert_eq!(created_file["mode_applied"], true);
    assert_eq!(created_file["owner_applied"], true);
    assert_eq!(created_file["group_applied"], true);

    // Re-running with matching content, mode, owner, and group is a no-op.
    let second_file = execute_in_cwd(
        "fs.ensure_file",
        &json_map(json!({
            "path": "owned.txt",
            "content": "data\n",
            "mode": "0640",
            "owner": uid,
            "group": gid.to_string()
        })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(second_file["changed"], false);

    // Directory with caller's own numeric uid/gid is created then idempotent.
    let created_dir = execute_in_cwd(
        "fs.ensure_dir",
        &json_map(json!({
            "path": "owned-dir",
            "mode": "0750",
            "owner": uid,
            "group": gid
        })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(created_dir["changed"], true);
    assert_eq!(created_dir["owner_applied"], true);
    assert_eq!(created_dir["group_applied"], true);

    let second_dir = execute_in_cwd(
        "fs.ensure_dir",
        &json_map(json!({
            "path": "owned-dir",
            "mode": "0750",
            "owner": uid.to_string(),
            "group": gid.to_string()
        })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(second_dir["changed"], false);

    // Name lookup resolves "root" (and unknown names fail cleanly before writing).
    let missing_user = execute_in_cwd(
        "fs.ensure_file",
        &json_map(json!({
            "path": "must-not-exist",
            "content": "x\n",
            "owner": "execute_no_such_user_317"
        })),
        &[],
        dir.path(),
    );
    assert!(missing_user.is_err());
    assert!(!dir.path().join("must-not-exist").exists());

    let missing_group = execute_in_cwd(
        "fs.ensure_dir",
        &json_map(json!({
            "path": "must-not-exist-dir",
            "group": "execute_no_such_group_317"
        })),
        &[],
        dir.path(),
    );
    assert!(missing_group.is_err());
    assert!(!dir.path().join("must-not-exist-dir").exists());

    // Invalid types/empty/whitespace are rejected.
    for bad in [
        json!(""),
        json!(" root"),
        json!(-1),
        json!(true),
        json!("a\0b"),
    ] {
        assert!(execute_in_cwd(
            "fs.ensure_file",
            &json_map(json!({"path": "bad", "content": "x", "owner": bad})),
            &[],
            dir.path()
        )
        .is_err());
    }

    // Confirm `getpwnam("root")` resolves to uid 0 (if root exists, we don't try to chown unless already uid 0).
    if uid == 0 {
        let root_file = execute_in_cwd(
            "fs.ensure_file",
            &json_map(json!({"path": "root.txt", "content": "r\n", "owner": root_name, "group": root_name})),
            &[],
            dir.path(),
        )
        .unwrap();
        assert_eq!(root_file["owner_applied"], true);
    }
}

// --- explain --json elevated surfacing ---

#[test]
fn explain_surfaces_elevated_calls_without_breaking_non_elevated_plans() {
    let work = tempfile::tempdir().unwrap();
    let manifests = work.path().join("manifests");
    fs::create_dir(&manifests).unwrap();
    fs::write(
        manifests.join("plain.echo.json"),
        json!({
            "name": "plain.echo",
            "binary": "printf",
            "accepts_stdin": false,
            "parameters": {},
            "arguments": [{"literal": "hi"}],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": {"kind": "oneshot"},
                "capabilities": ["stdout.write"],
                "effects": ["stdout.write"]
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        manifests.join("elevated.ensure.json"),
        json!({
            "name": "elevated.ensure",
            "binary": "@execute-applet",
            "accepts_stdin": false,
            "parameters": {
                "path": {"type": "path", "required": true},
                "content": {"type": "string", "required": true},
                "mode": {"type": "string", "pattern": "octal_mode"}
            },
            "arguments": [{"literal": "fs.ensure_file"}, {"literal": "--args"}, {"json_arguments": true}],
            "contract": {
                "version": 1,
                "backend": "in_process",
                "lifecycle": {"kind": "oneshot"},
                "capabilities": ["privilege.elevate", "filesystem.write"],
                "effects": ["filesystem.write"]
            }
        })
        .to_string(),
    )
    .unwrap();
    let registry = Registry::load(&manifests).unwrap();

    // Non-elevated plan omits elevated keys (stays valid under strict v1/v2 schemas).
    let plain_prog = parse("run plain.echo\n").unwrap();
    let plain_v2 = explain_json(&plain_prog, &registry, "plain.program").unwrap();
    assert!(plain_v2.get("elevated").is_none());
    assert!(plain_v2["summary"].get("elevated").is_none());
    assert!(plain_v2["summary"].get("elevated_invocations").is_none());
    assert!(plain_v2["steps"][0].get("elevated").is_none());
    let plain_v1 = explain_json_v1(&plain_prog, &registry, "plain.program").unwrap();
    assert!(plain_v1.get("elevated").is_none());
    assert!(plain_v1["summary"].get("elevated").is_none());

    // Elevated manifest call surfaces in top-level `elevated`, row, and summary with sha256 redaction.
    let secret = "SECRET-SUDOERS-RULE\n";
    let elev_prog = parse(&format!(
        "run elevated.ensure with path \"/etc/sudoers.d/dev\" and content \"{}\" and mode \"0440\"\n",
        secret.replace('\n', "\\n")
    ))
    .unwrap();
    let elev_plan = explain_json(&elev_prog, &registry, "elev.program").unwrap();
    assert_eq!(elev_plan["summary"]["elevated"], true);
    assert_eq!(elev_plan["summary"]["elevated_invocations"], 1);
    assert_eq!(elev_plan["summary"]["privileged"], true);
    assert_eq!(elev_plan["steps"][0]["elevated"], true);
    assert_eq!(elev_plan["steps"][0]["privileged"], true);
    let elevated = elev_plan["elevated"].as_array().expect("elevated list");
    assert_eq!(elevated.len(), 1);
    assert_eq!(elevated[0]["applet"], "elevated.ensure");
    let audit_text = elevated[0]["audit"].to_string();
    assert!(!audit_text.contains("SECRET-SUDOERS-RULE"));
    assert!(audit_text.contains(&sha256_hex(secret.as_bytes())));
    assert_eq!(elevated[0]["audit"]["mode"], "0440");

    // Direct pkexec execute-applet --elevated invocation is also detected.
    let pkexec_prog = parse(
        "run \"pkexec\" with arguments [\"/usr/libexec/execute/execute-applet\", \"--elevated\"]\n",
    )
    .unwrap();
    let pkexec_plan = explain_json(&pkexec_prog, &registry, "pkexec.program").unwrap();
    assert_eq!(pkexec_plan["summary"]["elevated"], true);
    assert_eq!(pkexec_plan["elevated"][0]["audit"]["transport"], "pkexec");

    // attach_elevated_calls attaches AuditRecord entries without raw content.
    let mut attached = explain_json(&plain_prog, &registry, "plain.program").unwrap();
    let policy = ElevationPolicy::new(["/etc/sudoers.d/**"]).unwrap();
    let req = ElevatedRequest::new(
        "fs.ensure_file",
        json_map(json!({"path": "/etc/sudoers.d/x", "content": secret, "mode": "0440"})),
    )
    .unwrap();
    let auth = authorize_elevated(&req, &policy).unwrap();
    attach_elevated_calls(&mut attached, &[audit_record(&auth)]);
    assert_eq!(attached["summary"]["elevated"], true);
    assert_eq!(attached["summary"]["elevated_invocations"], 1);
    assert_eq!(attached["summary"]["privileged"], true);
    let attached_text = attached["elevated"].to_string();
    assert!(!attached_text.contains("SECRET-SUDOERS-RULE"));
    assert!(attached_text.contains(&sha256_hex(secret.as_bytes())));
}
