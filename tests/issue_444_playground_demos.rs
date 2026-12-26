//! Issue #444: desktop and Omarchy playground demos with side-by-side Bash
//! originals, bounded fake Hyprland/systemd/notification/Omarchy browser
//! applets, parse/explain validation, and deterministic execution checks.

use flow::{inputs, manifest::Registry, parser, runtime};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

const DESKTOP_DEMO_IDS: &[&str] = &[
    "omarchy-toggle-gaps",
    "omarchy-launch-or-focus",
    "omarchy-theme-rollback",
    "omarchy-monitor-hotplug",
    "omarchy-service-ensure",
];

const FAKE_DESKTOP_APPLETS: &[&str] = &[
    "hypr.get_option",
    "hypr.set_option",
    "hypr.clients",
    "hypr.monitors",
    "hypr.dispatch",
    "systemd.unit_state",
    "systemd.ensure",
    "notify.send",
    "omarchy.shell.summon",
];

fn load_examples() -> Vec<Value> {
    let raw: Value =
        serde_json::from_str(include_str!("../web/examples.json")).expect("valid examples.json");
    raw.as_array()
        .expect("examples.json must be a JSON array")
        .clone()
}

fn find_demo<'a>(examples: &'a [Value], id: &str) -> &'a Value {
    examples
        .iter()
        .find(|entry| entry["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("missing desktop demo {id:?} in web/examples.json"))
}

fn run_demo(source: &str, raw_inputs: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = parser::parse(source).expect("demo parses");
    let raw_map: BTreeMap<String, String> = raw_inputs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let supplied = inputs::parse_cli(&program.inputs, &raw_map).expect("inputs parse");
    let options = runtime::RunOptions {
        max_output_bytes: 1024 * 1024,
        command_timeout: Some(Duration::from_secs(5)),
        inputs: supplied,
        ..runtime::RunOptions::new(dir.path().into())
    };
    let manifests_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let registry = Registry::load(&manifests_dir).expect("load manifests");
    let result = runtime::run(&program, &registry, &options).expect("demo executes");
    String::from_utf8(result.output).expect("UTF-8 demo stdout")
}

#[test]
fn examples_json_schema_and_desktop_demos_are_valid() {
    let examples = load_examples();
    assert!(examples.len() >= 35, "expected at least 35 demos");

    let mut ids = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut titles = BTreeSet::new();
    for entry in &examples {
        let id = entry["id"].as_str().expect("string id");
        let file = entry["file"].as_str().expect("string file");
        let title = entry["title"].as_str().expect("string title");
        let subtitle = entry["subtitle"].as_str().expect("string subtitle");
        let expected = entry["expected"].as_str().expect("string expected");
        for key in ["group", "hint", "source"] {
            assert!(entry[key].is_string(), "{id}.{key} must be a string");
        }
        assert!(ids.insert(id), "duplicate id {id}");
        assert!(files.insert(file), "duplicate file {file}");
        assert!(titles.insert(title), "duplicate title {title}");
        assert!(title.chars().count() <= 40, "{id}: title too long");
        assert!(subtitle.chars().count() <= 70, "{id}: subtitle too long");
        assert!(!expected.is_empty(), "{id}: expected output is empty");
        assert!(
            file.ends_with(".program")
                && file
                    .strip_suffix(".program")
                    .is_some_and(|stem| !stem.is_empty()
                        && stem
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')),
            "{id}: invalid file name {file:?}"
        );
    }

    for id in DESKTOP_DEMO_IDS {
        let demo = find_demo(&examples, id);
        assert_eq!(demo["group"].as_str(), Some("Desktop and Omarchy"));
        let bash = demo["bash_original"]
            .as_str()
            .unwrap_or_else(|| panic!("{id} missing bash_original"));
        assert!(
            bash.starts_with("#!/usr/bin/env bash\n") && bash.lines().count() >= 4,
            "{id}: bash_original should be a realistic side-by-side Bash script"
        );
        assert!(
            !demo["source"].as_str().unwrap().contains("text.concat"),
            "{id}: must not use text.concat"
        );
    }
}

#[test]
fn desktop_demos_parse_validate_and_explain_cleanly() {
    let examples = load_examples();
    let manifests_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let registry = Registry::load(&manifests_dir).expect("load manifests");
    let empty = BTreeMap::new();

    for id in DESKTOP_DEMO_IDS {
        let demo = find_demo(&examples, id);
        let source = demo["source"].as_str().expect("source string");
        let program =
            parser::parse(source).unwrap_or_else(|error| panic!("{id} failed to parse: {error:#}"));
        runtime::validate_with_arguments(&program, &registry, &empty)
            .unwrap_or_else(|error| panic!("{id} failed validation: {error:#}"));
        let plan = runtime::explain_with_inputs(&program, &registry, &empty)
            .unwrap_or_else(|error| panic!("{id} failed explain: {error:#}"));
        assert!(
            !plan.trim().is_empty(),
            "{id} produced an empty explain plan"
        );
    }
}

#[test]
fn desktop_demos_match_expected_outputs_and_react_to_inputs() {
    let examples = load_examples();

    for id in DESKTOP_DEMO_IDS {
        let demo = find_demo(&examples, id);
        let source = demo["source"].as_str().expect("source string");
        let expected = demo["expected"].as_str().expect("expected string");
        let actual = run_demo(source, &[]);
        assert_eq!(actual, expected, "unexpected default output for {id}");
    }

    let gaps = find_demo(&examples, "omarchy-toggle-gaps")["source"]
        .as_str()
        .unwrap();
    let gaps_on = run_demo(gaps, &[("gaps_in", "0"), ("gaps_out", "0")]);
    assert!(gaps_on.contains("Hyprland gaps enabled: 0/0 -> 5/10\n"));
    assert!(gaps_on.contains("Notify: Window gaps enabled\n"));

    let launch = find_demo(&examples, "omarchy-launch-or-focus")["source"]
        .as_str()
        .unwrap();
    let spawned = run_demo(
        launch,
        &[("target_class", "obsidian"), ("launch_cmd", "obsidian")],
    );
    assert!(spawned.contains("Launched obsidian\n"));
    assert!(spawned.contains("Dispatch: exec obsidian\n"));

    let theme = find_demo(&examples, "omarchy-theme-rollback")["source"]
        .as_str()
        .unwrap();
    let committed = run_demo(theme, &[("reload_ok", "true")]);
    assert!(committed.contains("Theme committed: tokyo-night -> catppuccin (active: catppuccin)\n"));
    assert!(committed.contains("\"rolled_back\":false"));

    let monitor = find_demo(&examples, "omarchy-monitor-hotplug")["source"]
        .as_str()
        .unwrap();
    let mobile = run_demo(monitor, &[("external_connected", "false")]);
    assert!(mobile.contains("Monitor profile: mobile (eDP-1 1920x1080@60)\n"));
    assert!(mobile.contains("Monitors: 1\n"));

    let service = find_demo(&examples, "omarchy-service-ensure")["source"]
        .as_str()
        .unwrap();
    let applied = run_demo(service, &[("dry_run", "false")]);
    assert!(applied.contains("Systemd ensure plan (ok)\n"));
    assert!(applied.contains("\"dry_run\":false,\"outcome\":\"ok\""));
}

#[test]
fn browser_applets_define_bounded_fake_desktop_backends() {
    let source = include_str!("../src/browser/applets.rs");
    for applet in FAKE_DESKTOP_APPLETS {
        assert!(
            source.contains(&format!("\"{applet}\"")),
            "src/browser/applets.rs missing fake desktop applet {applet}"
        );
    }
    for required in [
        "pub const DESKTOP_APPLETS",
        "pub struct DesktopState",
        "pub struct DesktopUnit",
        "pub fn is_desktop_applet",
        "HYPR_DISPATCH_ALLOWLIST",
        "MAX_DESKTOP_OPTIONS",
        "MAX_DESKTOP_CLIENTS",
        "MAX_DESKTOP_MONITORS",
        "MAX_DESKTOP_UNITS",
        "MAX_DESKTOP_LOG",
    ] {
        assert!(
            source.contains(required),
            "src/browser/applets.rs missing {required}"
        );
    }
    assert!(
        !source.contains("unsafe"),
        "src/browser/applets.rs must not use unsafe"
    );
    assert!(
        !source.contains("std::fs")
            && !source.contains("std::net")
            && !source.contains("std::process"),
        "src/browser/applets.rs must stay host-I/O free and wasm32-safe"
    );
}
