//! Integration tests for GitHub issue #316: native Hyprland IPC protocol,
//! Unix socket transport, `hypr.request` / `hypr.events` applets, and manifests.

use flow::manifest::Registry;
use serde_json::Value;

#[cfg(unix)]
use flow::applets::{self, AppletErrorKind};
#[cfg(unix)]
use flow::hypr_ipc::{self, Channel, EventOptions, HyprIpcError, Request, SocketTarget};
#[cfg(unix)]
use serde_json::json;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
const MONITORS_FIXTURE: &str = r#"[{"id":0,"name":"DP-1","description":"Dell U2720Q","make":"Dell",
    "width":3840,"height":2160,"refreshRate":59.997,"x":0,"y":0,
    "activeWorkspace":{"id":1,"name":"1"},"specialWorkspace":{"id":0,"name":""},
    "reserved":[0,0,0,0],"scale":1.5,"transform":0,"focused":true,"dpmsStatus":true,
    "vrr":false,"futureField":{"nested":[1,2]}}]"#;

#[cfg(unix)]
const CLIENTS_FIXTURE: &str = r#"[{"address":"0x55d5c0a1b2c0","mapped":true,"hidden":false,
    "at":[10,20],"size":[800,600],"workspace":{"id":2,"name":"2"},"floating":false,
    "monitor":0,"class":"firefox","title":"Mail, Calendar - Mozilla Firefox",
    "initialClass":"firefox","initialTitle":"Mozilla Firefox","pid":4242,
    "focusHistoryID":0,"futureClientFlag":true}]"#;

#[cfg(unix)]
const WORKSPACES_FIXTURE: &str = r#"[{"id":1,"name":"1","monitor":"DP-1","monitorID":0,
    "windows":2,"hasfullscreen":false,"tiledLayout":"dwindle"}]"#;

#[cfg(unix)]
const ACTIVEWORKSPACE_FIXTURE: &str = r#"{"id":2,"name":"2","monitor":"DP-1","monitorID":0,
    "windows":1,"lastwindow":"0x55d5c0a1b2c0","extraField":"ok"}"#;

#[cfg(unix)]
const BINDS_FIXTURE: &str = r#"[{"locked":false,"mouse":false,"release":false,"repeat":false,
    "modmask":64,"submap":"","key":"Return","keycode":0,"description":"Terminal",
    "dispatcher":"exec","arg":"kitty","futureBindField":1}]"#;

#[cfg(unix)]
const DEVICES_FIXTURE: &str = r#"{"mice":[{"name":"logitech"}],"keyboards":[{"name":"at-translated"}],
    "tablets":[],"touch":[],"switches":[],"extraDeviceGroup":[]}"#;

#[cfg(unix)]
const INSTANCES_FIXTURE: &str = r#"[{"instance":"sig_abc","time":1700000000,"pid":1234,
    "wl_socket":"wayland-1","extra":true}]"#;

#[cfg(unix)]
fn spawn_request_server(
    sock_path: &Path,
    expected_requests: usize,
    handler: impl Fn(&str) -> String + Send + 'static,
) -> (Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(sock_path).expect("bind fake .socket.sock");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen);
    let handle = thread::spawn(move || {
        for _ in 0..expected_requests {
            let (mut stream, _) = listener.accept().expect("accept request client");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("set server timeout");
            let mut req = Vec::new();
            let _ = stream.read_to_end(&mut req);
            let text = String::from_utf8_lossy(&req).into_owned();
            let reply = handler(&text);
            seen_clone.lock().expect("lock seen").push(text);
            let _ = stream.write_all(reply.as_bytes());
            let _ = stream.flush();
        }
    });
    (seen, handle)
}

#[cfg(unix)]
fn call_applet(op: &str, args: Value, cwd: &Path) -> Result<Value, applets::AppletError> {
    applets::execute_in_cwd(op, args.as_object().expect("args object"), b"", cwd)
}

#[cfg(unix)]
#[test]
fn socket_protocol_covers_typed_queries_verbs_and_batch() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join(".socket.sock");
    let (seen, handle) = spawn_request_server(&sock, 12, |req| match req {
        "j/monitors" => MONITORS_FIXTURE.to_string(),
        "j/workspaces" => WORKSPACES_FIXTURE.to_string(),
        "j/clients" => CLIENTS_FIXTURE.to_string(),
        "j/activewindow" => "{}".to_string(),
        "j/activeworkspace" => ACTIVEWORKSPACE_FIXTURE.to_string(),
        "j/binds" => BINDS_FIXTURE.to_string(),
        "j/devices" => DEVICES_FIXTURE.to_string(),
        "j/configerrors" => r#"["line 3: bad option"]"#.to_string(),
        "j/instances" => INSTANCES_FIXTURE.to_string(),
        "j/getoption general:gaps_in" => {
            r#"{"option":"general:gaps_in","custom":"5 5 5 5","set":true}"#.to_string()
        }
        "[[BATCH]]reload;keyword general:border_size 2" => "ok\n\n\nok".to_string(),
        "eval hl.dsp.focus({})" => "ok".to_string(),
        other => format!("unexpected: {other}"),
    });

    let t = Duration::from_secs(2);
    let monitors = hypr_ipc::parse_monitors(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "monitors",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(monitors[0].name, "DP-1");
    assert!(monitors[0].rest.contains_key("futureField"));

    let workspaces = hypr_ipc::parse_workspaces(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "workspaces",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(workspaces[0].monitor_id, Some(0));

    let clients = hypr_ipc::parse_clients(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "clients",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(clients[0].class, "firefox");
    assert!(clients[0].rest.contains_key("futureClientFlag"));

    let active = hypr_ipc::parse_activewindow(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "activewindow",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(active, None);

    let active_ws = hypr_ipc::parse_activeworkspace(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "activeworkspace",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(active_ws.id, 2);
    assert!(active_ws.rest.contains_key("extraField"));

    let binds = hypr_ipc::parse_binds(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "binds",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(binds[0].dispatcher, "exec");
    assert!(binds[0].rest.contains_key("futureBindField"));

    let devices = hypr_ipc::parse_devices(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "devices",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(devices.mice.len(), 1);
    assert!(devices.rest.contains_key("extraDeviceGroup"));

    let errs = hypr_ipc::parse_configerrors(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "configerrors",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(errs, vec!["line 3: bad option"]);

    let instances = hypr_ipc::parse_instances(
        &hypr_ipc::send_request(
            &sock,
            &hypr_ipc::encode(&Request::Query {
                verb: "instances",
                json: true,
            })
            .unwrap(),
            t,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(instances[0].instance, "sig_abc");
    assert!(instances[0].rest.contains_key("extra"));

    let opt = hypr_ipc::send_request(
        &sock,
        &hypr_ipc::encode(&Request::GetOption {
            name: "general:gaps_in",
            json: true,
        })
        .unwrap(),
        t,
    )
    .unwrap();
    let opt_json: Value = serde_json::from_slice(&opt).unwrap();
    assert_eq!(opt_json["option"], "general:gaps_in");

    let batch_reply = hypr_ipc::send_batch(
        &sock,
        &[
            Request::Reload,
            Request::Keyword {
                option: "general:border_size",
                value: "2",
            },
        ],
        t,
    )
    .unwrap();
    assert_eq!(batch_reply, b"ok\n\n\nok");

    let eval_reply = hypr_ipc::send_request(
        &sock,
        &hypr_ipc::encode(&Request::Eval {
            expr: "hl.dsp.focus({})",
        })
        .unwrap(),
        t,
    )
    .unwrap();
    assert_eq!(hypr_ipc::parse_ok_reply(&eval_reply), Ok(()));

    handle.join().unwrap();
    assert_eq!(seen.lock().unwrap().len(), 12);
}

#[cfg(unix)]
#[test]
fn new_verbs_encode_and_reject_hostile_inputs() {
    assert_eq!(hypr_ipc::encode(&Request::Reload).unwrap(), b"reload");
    assert_eq!(
        hypr_ipc::encode(&Request::Eval { expr: "return 1" }).unwrap(),
        b"eval return 1"
    );
    assert_eq!(
        hypr_ipc::encode(&Request::Keyword {
            option: "general:gaps_in",
            value: "5",
        })
        .unwrap(),
        b"keyword general:gaps_in 5"
    );
    assert_eq!(
        hypr_ipc::encode(&Request::SetCursor {
            theme: "Adwaita",
            size: 24,
        })
        .unwrap(),
        b"setcursor Adwaita 24"
    );
    assert_eq!(
        hypr_ipc::encode(&Request::SwitchXkbLayout {
            device: "at-translated-set-2-keyboard",
            cmd: "next",
        })
        .unwrap(),
        b"switchxkblayout at-translated-set-2-keyboard next"
    );
    assert_eq!(
        hypr_ipc::encode(&Request::SetEnv {
            name: "MY_VAR",
            value: "hello world",
        })
        .unwrap(),
        b"setenv MY_VAR hello world"
    );
    assert_eq!(
        hypr_ipc::encode(&Request::Plugin {
            action: "list",
            target: None,
        })
        .unwrap(),
        b"plugin list"
    );
    assert_eq!(
        hypr_ipc::encode(&Request::Plugin {
            action: "load",
            target: Some("/tmp/foo.so"),
        })
        .unwrap(),
        b"plugin load /tmp/foo.so"
    );

    assert!(hypr_ipc::encode(&Request::Eval { expr: "" }).is_err());
    assert!(hypr_ipc::encode(&Request::Eval { expr: "a\nb" }).is_err());
    assert!(hypr_ipc::encode_batch(&[Request::Eval { expr: "a;b" }]).is_err());
    assert!(hypr_ipc::encode(&Request::SetCursor {
        theme: "bad theme",
        size: 24,
    })
    .is_err());
    assert!(hypr_ipc::encode(&Request::SwitchXkbLayout {
        device: "kbd",
        cmd: "exec",
    })
    .is_err());
    assert!(hypr_ipc::encode(&Request::SetEnv {
        name: "1BAD",
        value: "x",
    })
    .is_err());
    assert!(hypr_ipc::encode(&Request::Plugin {
        action: "remove",
        target: None,
    })
    .is_err());
}

#[cfg(unix)]
#[test]
fn discover_instance_picks_newest_live_socket_and_skips_stale_dirs() {
    let runtime = tempfile::tempdir().unwrap();
    let hypr = runtime.path().join("hypr");
    let stale_dir = hypr.join("stale_sig");
    let live_dir = hypr.join("live_sig");
    std::fs::create_dir_all(&stale_dir).unwrap();
    std::fs::create_dir_all(&live_dir).unwrap();

    // Create a stale socket file (bind then drop listener).
    let stale_sock = stale_dir.join(".socket.sock");
    {
        let _listener = UnixListener::bind(&stale_sock).unwrap();
    }

    // Bind a live socket.
    let live_sock = live_dir.join(".socket.sock");
    let _listener = UnixListener::bind(&live_sock).unwrap();

    let runtime_str = runtime.path().to_str().unwrap();
    let found = hypr_ipc::discover_instance(runtime_str).unwrap();
    assert_eq!(found, "live_sig");

    let resolved = hypr_ipc::resolve_socket_path(
        &SocketTarget {
            socket_path: None,
            runtime_dir: Some(runtime_str),
            signature: None,
        },
        Channel::Request,
    )
    .unwrap();
    assert_eq!(resolved, live_sock);
}

#[cfg(unix)]
#[test]
fn applet_hypr_request_focus_app_and_verbs() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join(".socket.sock");
    let sock_str = sock.to_str().unwrap();
    let (seen, handle) = spawn_request_server(&sock, 7, |req| match req {
        "j/clients" => CLIENTS_FIXTURE.to_string(),
        "dispatch focuswindow address:0x55d5c0a1b2c0" => "ok".to_string(),
        "reload" => "ok".to_string(),
        "j/getoption general:gaps_in" => {
            r#"{"option":"general:gaps_in","int":5,"set":true}"#.to_string()
        }
        "keyword general:border_size 3" => "ok".to_string(),
        "[[BATCH]]reload;j/configerrors" => "ok\n\n\n[]".to_string(),
        "j/activewindow" => "{}".to_string(),
        other => format!("error: unexpected {other}"),
    });

    // Focus-app flow: query clients, pick firefox address, dispatch focuswindow.
    let clients = call_applet(
        "hypr.request",
        json!({ "verb": "clients", "socket_path": sock_str }),
        dir.path(),
    )
    .unwrap();
    let target_addr = clients
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["class"] == "firefox")
        .unwrap()["address"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(target_addr, "0x55d5c0a1b2c0");

    let focused = call_applet(
        "hypr.request",
        json!({
            "verb": "dispatch",
            "args": ["focuswindow", format!("address:{target_addr}")],
            "socket_path": sock_str,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(focused, json!({ "ok": true }));

    assert_eq!(
        call_applet(
            "hypr.request",
            json!({ "verb": "reload", "socket_path": sock_str }),
            dir.path(),
        )
        .unwrap(),
        json!({ "ok": true })
    );

    let option = call_applet(
        "hypr.request",
        json!({ "verb": "getoption", "option": "general:gaps_in", "socket_path": sock_str }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(option["int"], 5);

    assert_eq!(
        call_applet(
            "hypr.request",
            json!({
                "verb": "keyword",
                "option": "general:border_size",
                "value": "3",
                "socket_path": sock_str,
            }),
            dir.path(),
        )
        .unwrap(),
        json!({ "ok": true })
    );

    let batch = call_applet(
        "hypr.request",
        json!({
            "batch": [
                { "verb": "reload" },
                { "verb": "configerrors", "json": true },
            ],
            "socket_path": sock_str,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(batch["ok"], true);
    assert_eq!(batch["count"], 2);

    let active = call_applet(
        "hypr.request",
        json!({ "verb": "activewindow", "socket_path": sock_str }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(active, Value::Null);

    handle.join().unwrap();
    assert_eq!(seen.lock().unwrap().len(), 7);
}

#[cfg(unix)]
#[test]
fn applet_hypr_request_rejects_bad_reply_and_dry_run_skips_socket() {
    let dir = tempfile::tempdir().unwrap();
    let dry = call_applet(
        "hypr.request",
        json!({ "verb": "monitors", "json": true, "dry_run": true }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(dry, json!({ "dry_run": true, "encoded": "j/monitors" }));

    let sock = dir.path().join(".socket.sock");
    let (_, handle) = spawn_request_server(&sock, 1, |_| "Invalid dispatcher".to_string());
    let err = call_applet(
        "hypr.request",
        json!({
            "dispatcher": "bogus",
            "args": ["1"],
            "socket_path": sock.to_str().unwrap(),
        }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.code, "hypr_rejected");
    assert_eq!(err.kind, AppletErrorKind::Permanent);
    handle.join().unwrap();
}

#[cfg(unix)]
#[test]
fn applet_hypr_events_filters_coalesces_skips_malformed_and_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join(".socket2.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    // Monitor-watch burst: noise, malformed line, repeated monitoradded, configreloaded.
    let writer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let payload = concat!(
            "activewindow>>kitty,shell, title\n",
            "not-an-event\n",
            "monitoradded>>DP-1\n",
            "monitoradded>>DP-2\n",
            "configreloaded>>\n",
            "monitorremoved>>HDMI-A-1\n",
            "monitorremoved>>HDMI-A-1\n",
        );
        stream.write_all(payload.as_bytes()).unwrap();
        stream.flush().unwrap();
        thread::sleep(Duration::from_millis(120));
    });

    let res = call_applet(
        "hypr.events",
        json!({
            "socket_path": sock.to_str().unwrap(),
            "events": ["monitoradded", "monitorremoved", "configreloaded"],
            "max_events": 10,
            "coalesce_ms": 60,
            "timeout_ms": 400,
        }),
        dir.path(),
    )
    .unwrap();
    writer.join().unwrap();

    let events = res["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["name"], "monitoradded");
    assert_eq!(events[0]["data"], "DP-2");
    assert_eq!(events[0]["fields"], json!(["DP-2"]));
    assert_eq!(events[1]["name"], "configreloaded");
    assert_eq!(events[1]["fields"], json!([]));
    assert_eq!(events[2]["name"], "monitorremoved");
    assert_eq!(events[2]["data"], "HDMI-A-1");
    assert_eq!(res["coalesced"], 2);
    assert_eq!(res["malformed"], 1);
    assert_eq!(res["eof"], true);

    // Timeout on a quiet socket returns timed_out: true without error.
    let quiet_sock = dir.path().join("quiet.socket2.sock");
    let quiet_listener = UnixListener::bind(&quiet_sock).unwrap();
    let quiet_server = thread::spawn(move || {
        let (_stream, _) = quiet_listener.accept().unwrap();
        thread::sleep(Duration::from_millis(200));
    });
    let timed = call_applet(
        "hypr.events",
        json!({
            "socket_path": quiet_sock.to_str().unwrap(),
            "max_events": 1,
            "timeout_ms": 50,
        }),
        dir.path(),
    )
    .unwrap();
    quiet_server.join().unwrap();
    assert_eq!(timed["timed_out"], true);
    assert_eq!(timed["events"], json!([]));
}

#[cfg(unix)]
#[test]
fn raw_event_trace_decodes_known_field_counts() {
    let dir = tempfile::tempdir().unwrap();
    let res = call_applet(
        "hypr.events",
        json!({
            "raw": "openwindow>>0x1,2,firefox,Mail, Calendar\nactivewindow>>kitty,term, here\n",
            "max_events": 5,
        }),
        dir.path(),
    )
    .unwrap();
    let events = res["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0]["fields"],
        json!(["0x1", "2", "firefox", "Mail, Calendar"])
    );
    assert_eq!(events[1]["fields"], json!(["kitty", "term, here"]));
    assert_eq!(res["eof"], true);

    let err = call_applet(
        "hypr.events",
        json!({
            "raw": "monitoradded>>DP-1",
            "socket_path": "/tmp/should-not-combine",
        }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.kind, AppletErrorKind::Permanent);
}

#[cfg(unix)]
#[test]
fn listen_events_keeps_partial_line_across_timeout_slices() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("split.socket2.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let writer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(b"workspacev2>>3,").unwrap();
        stream.flush().unwrap();
        // Exceed the 100ms internal poll slice so the line splits across a timeout tick.
        thread::sleep(Duration::from_millis(140));
        stream.write_all(b"dev\n").unwrap();
        stream.flush().unwrap();
    });
    let collected = hypr_ipc::listen_events(
        &sock,
        &EventOptions {
            filter: vec!["workspacev2".to_string()],
            max_events: Some(1),
            timeout: Some(Duration::from_millis(500)),
            coalesce: None,
        },
        || Ok(()),
    )
    .unwrap();
    writer.join().unwrap();
    assert_eq!(collected.events.len(), 1);
    assert_eq!(collected.events[0].name, "workspacev2");
    assert_eq!(collected.events[0].data, "3,dev");
}

#[cfg(unix)]
#[test]
fn request_socket_timeout_maps_to_timeout_error() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hang.socket.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(200));
    });
    let err = hypr_ipc::send_request(&sock, b"j/monitors", Duration::from_millis(40)).unwrap_err();
    server.join().unwrap();
    assert_eq!(err, HyprIpcError::Timeout);
}

#[test]
fn hypr_manifests_validate_and_match_port_contracts() {
    let request_src = include_str!("../manifests/core.hypr_request.json");
    let events_src = include_str!("../manifests/core.hypr_events.json");
    let registry = Registry::from_sources(&[request_src, events_src]).expect("manifests load");
    assert!(registry.manifests().unwrap().len() == 2);

    for (label, src) in [
        ("core.hypr_request.json", request_src),
        ("core.hypr_events.json", events_src),
    ] {
        let doc: Value = serde_json::from_str(src).unwrap();
        assert_eq!(doc["binary"], "@execute-applet", "{label}");
        assert_eq!(doc["contract"]["backend"], "in_process", "{label}");
        assert!(
            doc["phrases"].as_array().is_some_and(|p| !p.is_empty()),
            "{label} missing phrases"
        );

        let params = doc["parameters"].as_object().unwrap();
        let inputs = doc["contract"]["ports"]["inputs"].as_object().unwrap();
        assert_eq!(params.len(), inputs.len(), "{label} param/input count");
        for (name, param) in params {
            let ptype = param["type"].as_str().unwrap();
            assert_ne!(ptype, "text", "{label}.{name} must use string, not text");
            let port = inputs
                .get(name)
                .unwrap_or_else(|| panic!("{label} missing input port {name}"));
            let stype = port["schema"]["type"].as_str().unwrap();
            if ptype == "list" {
                assert_eq!(
                    stype, "list",
                    "{label}.{name} port must not be generic json"
                );
            }
        }

        let mut output_schema = doc["contract"]["output"].clone();
        if let Some(obj) = output_schema.as_object_mut() {
            obj.remove("encoding");
        }
        assert_eq!(
            output_schema, doc["contract"]["ports"]["outputs"]["value"]["schema"],
            "{label} output schema mismatch"
        );
    }
}
