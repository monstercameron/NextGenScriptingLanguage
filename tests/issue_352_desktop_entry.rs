//! Integration tests for issue #352: Desktop Entry applets (`desktop.entry_get`,
//! `desktop.entry_set`, `desktop.exec_argv`, `desktop.entry_read`,
//! `desktop.entry_write`, `desktop.default_for`, `desktop.set_default`) and
//! manifest consistency across all 7 `manifests/core.desktop_*.json` files.

use flow::applets::{execute_in_cwd, AppletError, AppletErrorKind};
use flow::desktop_entry;
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn run(operation: &str, args: Value, cwd: &Path) -> Result<Value, AppletError> {
    let map: Map<String, Value> = args.as_object().cloned().expect("expected JSON object");
    execute_in_cwd(operation, &map, b"", cwd)
}

fn manifest_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

const SAMPLE_ENTRY: &str = "\
# Hand-maintained entry
[Desktop Entry]
Version=1.0
Type=Application
Name=Example Browser
Name[de]=Beispiel-Browser
Comment=Browse the web
Comment[de]=Im Web surfen
Exec=\"/opt/My Browser/browser\" %i %c %k %U
Icon=example-browser
Terminal=false
NoDisplay=false
MimeType=text/html;x-scheme-handler/https;
Categories=Network;WebBrowser;
StartupWMClass=example-browser

[Desktop Action new-window]
Name=New Window
Exec=\"/opt/My Browser/browser\" --new-window %i %c %k
";

#[test]
fn named_groups_read_edit_and_isolate_from_desktop_entry() {
    let dir = tempfile::tempdir().unwrap();
    let action = "Desktop Action new-window";

    assert_eq!(
        run(
            "desktop.entry_get",
            json!({"text": SAMPLE_ENTRY, "key": "Exec", "group": action}),
            dir.path()
        )
        .unwrap(),
        json!("\"/opt/My Browser/browser\" --new-window %i %c %k")
    );
    assert_eq!(
        run(
            "desktop.entry_get",
            json!({"text": SAMPLE_ENTRY, "key": "Icon", "group": action}),
            dir.path()
        )
        .unwrap(),
        Value::Null
    );

    let updated = run(
        "desktop.entry_set",
        json!({
            "text": SAMPLE_ENTRY,
            "group": action,
            "key": "Name",
            "value": "Open New Window\nExec=/bin/evil"
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(updated["changed"], json!(true));
    let updated_text = updated["text"].as_str().unwrap();
    // No injected Exec line may appear.
    assert_eq!(
        updated_text
            .lines()
            .filter(|line| line.starts_with("Exec="))
            .count(),
        2
    );
    // [Desktop Entry] Name is untouched.
    assert_eq!(
        run(
            "desktop.entry_get",
            json!({"text": updated_text, "key": "Name"}),
            dir.path()
        )
        .unwrap(),
        json!("Example Browser")
    );
    assert_eq!(
        run(
            "desktop.entry_get",
            json!({"text": updated_text, "group": action, "key": "Name"}),
            dir.path()
        )
        .unwrap(),
        json!("Open New Window\nExec=/bin/evil")
    );

    // Setting the same value again is a no-op.
    let same = run(
        "desktop.entry_set",
        json!({
            "text": updated_text,
            "group": action,
            "key": "Name",
            "value": "Open New Window\nExec=/bin/evil"
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(same["changed"], json!(false));

    // Missing named group is appended at the end.
    let added = run(
        "desktop.entry_set",
        json!({
            "text": SAMPLE_ENTRY,
            "group": "Desktop Action private",
            "key": "Exec",
            "value": "browser --incognito"
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(added["changed"], json!(true));
    assert!(added["text"]
        .as_str()
        .unwrap()
        .contains("[Desktop Action private]\nExec=browser --incognito\n"));

    // Hostile group names are refused.
    for bad in ["A]", "A[B", "", "Bad\nGroup", "Bad\tGroup"] {
        assert!(run(
            "desktop.entry_get",
            json!({"text": SAMPLE_ENTRY, "group": bad, "key": "Name"}),
            dir.path()
        )
        .is_err());
        assert!(run(
            "desktop.entry_set",
            json!({"text": SAMPLE_ENTRY, "group": bad, "key": "Name", "value": "x"}),
            dir.path()
        )
        .is_err());
    }
}

#[test]
fn exec_argv_expands_icon_name_location_and_named_group_safely() {
    let dir = tempfile::tempdir().unwrap();

    // Direct Exec value with explicit %i, %c, %k context.
    let argv = run(
        "desktop.exec_argv",
        json!({
            "text": "app %i %c %k %U",
            "icon": "my icon $HOME",
            "name": "My App %U; rm -rf /",
            "location": "/home/u/My Apps/my.desktop",
            "urls": ["https://example.com/a b?c=1&d=2"]
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        argv,
        json!([
            "app",
            "--icon",
            "my icon $HOME",
            "My App %U; rm -rf /",
            "/home/u/My Apps/my.desktop",
            "https://example.com/a b?c=1&d=2"
        ])
    );

    // Empty icon drops %i completely.
    assert_eq!(
        run(
            "desktop.exec_argv",
            json!({"text": "app %i %k", "icon": "", "location": "/x.desktop"}),
            dir.path()
        )
        .unwrap(),
        json!(["app", "/x.desktop"])
    );

    // Full .desktop entry with named group and POSIX locale.
    let action_argv = run(
        "desktop.exec_argv",
        json!({
            "text": SAMPLE_ENTRY,
            "group": "Desktop Action new-window",
            "locale": "de_DE.UTF-8",
            "location": "/usr/share/applications/example.desktop"
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        action_argv,
        json!([
            "/opt/My Browser/browser",
            "--new-window",
            "--icon",
            "example-browser",
            "Beispiel-Browser",
            "/usr/share/applications/example.desktop"
        ])
    );

    // Legacy call shape (text, files, urls only) remains unchanged.
    assert_eq!(
        run(
            "desktop.exec_argv",
            json!({
                "text": "\"/opt/My Apps/edit\" --line=%f %U",
                "files": ["doc one.txt"],
                "urls": ["https://example.com/"]
            }),
            dir.path()
        )
        .unwrap(),
        json!([
            "/opt/My Apps/edit",
            "--line=doc one.txt",
            "https://example.com/"
        ])
    );
}

#[test]
fn entry_write_and_read_round_trip_hostile_webapp_install_values() {
    let dir = tempfile::tempdir().unwrap();
    let app_path = dir.path().join("applications/omarchy-webapp.desktop");

    let hostile_name = "  My App\nExec=/bin/evil\t\"quoted\"\\back  ";
    let hostile_comment = "100% safe\r\nType=Link";
    let hostile_url = "https://example.com/app?q=a b&x=$HOME`id`%U";
    let exec_argv = [
        "/opt/My Browser/chromium",
        "--app=https://example.com/app?q=a b&x=$HOME`id`%U",
        "--class=example-app",
    ];

    let written = run(
        "desktop.entry_write",
        json!({
            "path": app_path,
            "name": hostile_name,
            "comment": hostile_comment,
            "exec": exec_argv,
            "icon": "omarchy-webapp",
            "mime_types": ["text/html", "x-scheme-handler/https"],
            "categories": ["Network", "WebBrowser"],
            "terminal": false,
            "startup_wm_class": "example-app",
            "executable": true,
            "validate": true,
            "entries": {
                "X-Custom": "keep\\me;here"
            }
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(written["changed"], json!(true));
    assert_eq!(written["validated"], json!(true));

    let raw_text = fs::read_to_string(&app_path).unwrap();
    assert_eq!(
        raw_text.lines().filter(|l| l.starts_with("Exec=")).count(),
        1
    );
    assert_eq!(
        raw_text.lines().filter(|l| l.starts_with("Type=")).count(),
        1
    );
    desktop_entry::validate_entry_semantic(&raw_text).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&app_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    // Re-writing the exact same entry is idempotent.
    let second = run(
        "desktop.entry_write",
        json!({
            "path": app_path,
            "name": hostile_name,
            "comment": hostile_comment,
            "exec": exec_argv,
            "icon": "omarchy-webapp",
            "mime_types": ["text/html", "x-scheme-handler/https"],
            "categories": ["Network", "WebBrowser"],
            "terminal": false,
            "startup_wm_class": "example-app",
            "executable": true,
            "validate": true,
            "entries": {
                "X-Custom": "keep\\me;here"
            }
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(second["changed"], json!(false));

    // Read back and verify every field round-tripped without injection.
    let read = run("desktop.entry_read", json!({"path": app_path}), dir.path()).unwrap();
    assert_eq!(read["id"], json!("omarchy-webapp.desktop"));
    assert_eq!(read["type"], json!("Application"));
    assert_eq!(read["name"], json!(hostile_name));
    assert_eq!(read["comment"], json!(hostile_comment));
    assert_eq!(read["icon"], json!("omarchy-webapp"));
    assert_eq!(read["exec_argv"], json!(exec_argv));
    assert_eq!(
        read["mime_types"],
        json!(["text/html", "x-scheme-handler/https"])
    );
    assert_eq!(read["categories"], json!(["Network", "WebBrowser"]));
    assert_eq!(read["terminal"], json!(false));
    assert_eq!(read["startup_wm_class"], json!("example-app"));
    assert_eq!(read["groups"], json!(["Desktop Entry"]));
    assert!(read["exec"].as_str().unwrap().contains("%%U"));
    assert!(read["exec_argv"]
        .as_array()
        .unwrap()
        .iter()
        .any(|arg| arg.as_str() == Some(format!("--app={hostile_url}").as_str())));

    // Control characters are rejected.
    assert!(run(
        "desktop.entry_write",
        json!({
            "path": dir.path().join("bad-ctrl.desktop"),
            "name": "bad\u{1b}name",
            "exec": ["app"]
        }),
        dir.path()
    )
    .is_err());

    // Semantic validation rejects invalid Type, Terminal, and MimeType.
    assert!(run(
        "desktop.entry_write",
        json!({
            "path": dir.path().join("bad-type.desktop"),
            "type": "Widget",
            "name": "Widget"
        }),
        dir.path()
    )
    .is_err());
    assert!(run(
        "desktop.entry_write",
        json!({
            "path": dir.path().join("bad-term.desktop"),
            "name": "Term",
            "entries": {"Terminal": "yes"}
        }),
        dir.path()
    )
    .is_err());
    assert!(run(
        "desktop.entry_write",
        json!({
            "path": dir.path().join("bad-mime.desktop"),
            "name": "Mime",
            "mime_types": ["not-a-mime-type"]
        }),
        dir.path()
    )
    .is_err());

    // validate: false permits incomplete entries as long as syntax is valid.
    let partial = run(
        "desktop.entry_write",
        json!({
            "path": dir.path().join("partial.desktop"),
            "group": "Desktop Action Only",
            "entries": {"Exec": "tool --flag"},
            "validate": false
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(partial["changed"], json!(true));
    assert_eq!(partial["validated"], json!(false));
}

#[test]
fn entry_read_searches_dirs_and_handles_absence_and_bad_requests() {
    let dir = tempfile::tempdir().unwrap();
    let user_apps = dir.path().join("user/applications");
    let sys_apps = dir.path().join("sys/applications");
    fs::create_dir_all(&user_apps).unwrap();
    fs::create_dir_all(&sys_apps).unwrap();

    fs::write(sys_apps.join("browser.desktop"), SAMPLE_ENTRY).unwrap();
    fs::write(
        user_apps.join("browser.desktop"),
        SAMPLE_ENTRY.replace("Name=Example Browser", "Name=User Browser"),
    )
    .unwrap();
    fs::write(
        sys_apps.join("no-exec.desktop"),
        "[Desktop Entry]\nType=Directory\nName=Apps\n",
    )
    .unwrap();

    // Precedence: user_apps wins over sys_apps.
    let found = run(
        "desktop.entry_read",
        json!({
            "id": "browser.desktop",
            "search_dirs": [user_apps, sys_apps],
            "urls": ["https://example.org/page"]
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(found["name"], json!("User Browser"));
    assert_eq!(found["id"], json!("browser.desktop"));
    assert_eq!(
        found["exec_argv"],
        json!([
            "/opt/My Browser/browser",
            "--icon",
            "example-browser",
            "User Browser",
            user_apps.join("browser.desktop").to_string_lossy(),
            "https://example.org/page"
        ])
    );

    // Entry without Exec returns null exec and exec_argv.
    let dir_entry = run(
        "desktop.entry_read",
        json!({"id": "no-exec.desktop", "search_dirs": [user_apps, sys_apps]}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(dir_entry["exec"], Value::Null);
    assert_eq!(dir_entry["exec_argv"], Value::Null);

    // Missing id surfaces Absence error.
    let err = run(
        "desktop.entry_read",
        json!({"id": "missing.desktop", "search_dirs": [user_apps, sys_apps]}),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.kind, AppletErrorKind::Absence);

    // Invalid / traversal id rejected.
    assert!(run(
        "desktop.entry_read",
        json!({"id": "../browser.desktop", "search_dirs": [user_apps]}),
        dir.path()
    )
    .is_err());

    // Passing both path and id is rejected; passing neither is rejected.
    assert!(run(
        "desktop.entry_read",
        json!({"path": user_apps.join("browser.desktop"), "id": "browser.desktop"}),
        dir.path()
    )
    .is_err());
    assert!(run("desktop.entry_read", json!({}), dir.path()).is_err());
}

#[test]
fn default_for_and_set_default_launch_browser_flow() {
    let dir = tempfile::tempdir().unwrap();
    let apps_dir = dir.path().join("applications");
    let user_mime = dir.path().join("config/mimeapps.list");
    let sys_mime = dir.path().join("etc/xdg/mimeapps.list");
    fs::create_dir_all(&apps_dir).unwrap();
    fs::create_dir_all(sys_mime.parent().unwrap()).unwrap();

    fs::write(apps_dir.join("example-browser.desktop"), SAMPLE_ENTRY).unwrap();
    fs::write(
        apps_dir.join("alt-browser.desktop"),
        "[Desktop Entry]\nType=Application\nName=Alt Browser\nExec=alt-browser %U\n",
    )
    .unwrap();
    fs::write(
        &sys_mime,
        "\
[Default Applications]
x-scheme-handler/https=example-browser.desktop;
text/html=example-browser.desktop;

[Added Associations]
x-scheme-handler/https=alt-browser.desktop;
",
    )
    .unwrap();

    // Before user override, system default wins.
    let initial = run(
        "desktop.default_for",
        json!({
            "mime_type": "x-scheme-handler/https",
            "mimeapps_paths": [user_mime, sys_mime]
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(initial["default"], json!("example-browser.desktop"));
    assert_eq!(
        initial["associations"],
        json!(["example-browser.desktop", "alt-browser.desktop"])
    );
    assert_eq!(initial["source"], json!(sys_mime.to_string_lossy()));

    // Resolve and launch flow: read winning .desktop entry and expand %U.
    let entry = run(
        "desktop.entry_read",
        json!({
            "id": initial["default"],
            "search_dirs": [apps_dir],
            "urls": ["https://omarchy.org/docs"]
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        entry["exec_argv"],
        json!([
            "/opt/My Browser/browser",
            "--icon",
            "example-browser",
            "Example Browser",
            apps_dir.join("example-browser.desktop").to_string_lossy(),
            "https://omarchy.org/docs"
        ])
    );

    // Override user default with desktop.set_default.
    let set = run(
        "desktop.set_default",
        json!({
            "mime_type": "x-scheme-handler/https",
            "desktop_id": "alt-browser.desktop",
            "path": user_mime
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(set["changed"], json!(true));

    // Re-running set_default with the same default is a no-op.
    let set_again = run(
        "desktop.set_default",
        json!({
            "mime_type": "x-scheme-handler/https",
            "desktop_id": "alt-browser.desktop",
            "path": user_mime
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(set_again["changed"], json!(false));

    let overridden = run(
        "desktop.default_for",
        json!({
            "mime_type": "x-scheme-handler/https",
            "mimeapps_paths": [user_mime, sys_mime]
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(overridden["default"], json!("alt-browser.desktop"));
    assert_eq!(overridden["source"], json!(user_mime.to_string_lossy()));
    assert_eq!(
        overridden["associations"],
        json!(["alt-browser.desktop", "example-browser.desktop"])
    );

    // Removal in higher-precedence file hides lower-precedence default.
    let remove_mime = dir.path().join("override/mimeapps.list");
    fs::create_dir_all(remove_mime.parent().unwrap()).unwrap();
    fs::write(
        &remove_mime,
        "[Removed Associations]\ntext/html=example-browser.desktop;\n",
    )
    .unwrap();
    let hidden = run(
        "desktop.default_for",
        json!({
            "mime_type": "text/html",
            "mimeapps_paths": [remove_mime, sys_mime]
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(hidden["default"], Value::Null);
    assert_eq!(hidden["source"], Value::Null);
    assert_eq!(hidden["associations"], json!([]));

    // Hostile MIME types and desktop ids are rejected.
    assert!(run(
        "desktop.set_default",
        json!({"mime_type": "text/html\n", "desktop_id": "a.desktop", "path": user_mime}),
        dir.path()
    )
    .is_err());
    assert!(run(
        "desktop.set_default",
        json!({"mime_type": "text/html", "desktop_id": "../evil.desktop", "path": user_mime}),
        dir.path()
    )
    .is_err());
    assert!(run(
        "desktop.default_for",
        json!({"mime_type": "invalid", "mimeapps_paths": [user_mime]}),
        dir.path()
    )
    .is_err());
}

#[test]
fn all_desktop_manifests_load_and_match_contract_invariants() {
    let expected = [
        (
            "core.desktop_entry_get.json",
            "desktop.entry_get",
            vec!["text.transform"],
            Vec::<&str>::new(),
        ),
        (
            "core.desktop_entry_set.json",
            "desktop.entry_set",
            vec!["text.transform"],
            Vec::<&str>::new(),
        ),
        (
            "core.desktop_exec_argv.json",
            "desktop.exec_argv",
            vec!["text.transform"],
            Vec::<&str>::new(),
        ),
        (
            "core.desktop_entry_read.json",
            "desktop.entry_read",
            vec!["filesystem.read"],
            vec!["filesystem.read"],
        ),
        (
            "core.desktop_entry_write.json",
            "desktop.entry_write",
            vec!["filesystem.read", "filesystem.write", "filesystem.lock"],
            vec!["filesystem.write", "filesystem.lock"],
        ),
        (
            "core.desktop_default_for.json",
            "desktop.default_for",
            vec!["filesystem.read"],
            vec!["filesystem.read"],
        ),
        (
            "core.desktop_set_default.json",
            "desktop.set_default",
            vec!["filesystem.read", "filesystem.write", "filesystem.lock"],
            vec!["filesystem.write", "filesystem.lock"],
        ),
    ];

    let mut sources = Vec::new();
    for (file, name, expected_caps, expected_effects) in &expected {
        let path = manifest_dir().join(file);
        let raw = fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {file}: {e}"));
        let doc: Value =
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parsing {file}: {e}"));

        assert_eq!(doc["name"], json!(name), "{file}");
        let params = doc["parameters"].as_object().expect("parameters object");
        for (param_name, param_spec) in params {
            assert_ne!(
                param_spec["type"],
                json!("text"),
                "{file}: parameter {param_name} must use type \"string\", not \"text\""
            );
        }

        let contract = &doc["contract"];
        assert_eq!(contract["backend"], json!("in_process"), "{file}");
        assert_eq!(contract["capabilities"], json!(expected_caps), "{file}");
        assert_eq!(contract["effects"], json!(expected_effects), "{file}");

        let input_keys: BTreeSet<&str> = contract["ports"]["inputs"]
            .as_object()
            .expect("ports.inputs object")
            .keys()
            .map(String::as_str)
            .collect();
        let param_keys: BTreeSet<&str> = params.keys().map(String::as_str).collect();
        assert_eq!(
            input_keys, param_keys,
            "{file}: contract.ports.inputs must match parameters 1:1"
        );

        let mut output_without_encoding = contract["output"].as_object().unwrap().clone();
        output_without_encoding.remove("encoding");
        let port_output = contract["ports"]["outputs"]["value"]["schema"]
            .as_object()
            .unwrap();
        assert_eq!(
            &output_without_encoding, port_output,
            "{file}: contract.output must match ports.outputs.value.schema"
        );

        sources.push(raw);
    }

    let registry = Registry::from_sources(&sources).expect("all 7 manifests must validate");
    for (_, name, _, _) in expected {
        assert!(registry.resolve(name).is_ok(), "missing {name}");
    }
}
