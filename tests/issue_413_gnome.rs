//! Integration tests for GitHub issue #413: Ubuntu/GNOME desktop integration
//! (`gsettings.get`/`set`/`reset`/`list`, `dconf.dump`/`load`, `gnome.extensions`),
//! validators, `dconf` INI parser/serializer, Mutter `DisplayConfig` planner,
//! and manifest contract validation.

use flow::applets::execute_in_cwd;
use flow::ast::{Connection, StepKind, Value as AstValue};
use flow::contracts::{effect_category, AppletBackend};
use flow::gsettings_value::{
    format_gvariant_text, parse_dconf_dump, parse_gsettings_list, parse_gvariant_text,
    parse_mutter_display_state, plan_mutter_monitor_scale, serialize_dconf_dump,
    validate_dconf_path, validate_extension_uuid, validate_key_name, validate_schema_id,
    MUTTER_METHOD_PERSISTENT, MUTTER_METHOD_TEMPORARY,
};
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn args_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("args must be an object")
}

fn call(op: &str, args: Value, cwd: &Path) -> Result<Value, flow::applets::AppletError> {
    let map = args_map(args);
    execute_in_cwd(op, &map, b"", cwd)
}

fn ast_to_json(value: &AstValue) -> Value {
    match value {
        AstValue::String(s) => Value::String(s.clone()),
        AstValue::Integer(n) => json!(n),
        AstValue::Number(n) => Value::Number(n.clone()),
        AstValue::Bool(b) => Value::Bool(*b),
        AstValue::Null => Value::Null,
        AstValue::List(items) => Value::Array(items.iter().map(ast_to_json).collect()),
        AstValue::Record(fields) => {
            let mut map = Map::new();
            for (k, v) in fields {
                map.insert(k.clone(), ast_to_json(v));
            }
            Value::Object(map)
        }
        AstValue::Reference(reference) => {
            panic!("example values must be literals, found reference {reference:?}")
        }
    }
}

#[test]
fn gvariant_format_and_parse_round_trip() {
    for sample in [
        json!("prefer-dark"),
        json!("it's\n\t\"quoted\"\\done"),
        json!(true),
        json!(false),
        json!(0),
        json!(42),
        json!(-17),
        json!(1.25),
        json!(2.0),
        json!([]),
        json!(["a", "b", "c"]),
        json!({}),
        json!({
            "theme": "dark",
            "scale": 1.5,
            "nested": [1, true, "x"],
        }),
    ] {
        let encoded = format_gvariant_text(&sample).unwrap();
        let decoded = parse_gvariant_text(&encoded).unwrap();
        assert_eq!(decoded, sample, "round-trip failed for {encoded}");
    }
    assert!(format_gvariant_text(&json!(null)).is_err());
}

#[test]
fn validators_accept_valid_and_reject_hostile_inputs() {
    for ok in [
        "org.gnome.desktop.interface",
        "org.gnome.shell.extensions.user-theme",
        "ca.desrt.dconf-editor.Settings",
        "org.gtk.gtk4.Settings.FileChooser",
    ] {
        assert!(validate_schema_id(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "single",
        "-org.gnome.desktop",
        "org..desktop",
        ".org.gnome.desktop",
        "org.gnome.desktop.",
        "org.gnome.bad-;cmd",
        "org.gnome.bad path",
        "org.gnome.bad\n",
        "org.gnome.bad/slash",
        "org.gnome.bad-",
        "org.gnome.0digits",
    ] {
        assert!(
            validate_schema_id(bad).is_err(),
            "schema should be rejected: {bad:?}"
        );
    }

    for ok in [
        "color-scheme",
        "clock-format",
        "gtk-theme",
        "enable-hot-corners",
        "x",
        "a1-b2",
    ] {
        assert!(validate_key_name(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "-h",
        "--help",
        "Color-scheme",
        "color_scheme",
        "color--scheme",
        "color-scheme-",
        "1key",
        "color scheme",
        "color;scheme",
        "color/scheme",
        "color\0scheme",
    ] {
        assert!(
            validate_key_name(bad).is_err(),
            "key should be rejected: {bad:?}"
        );
    }

    for ok in [
        "/",
        "/org/gnome/desktop/interface/",
        "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/custom0/",
    ] {
        assert!(validate_dconf_path(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "org/gnome/",
        "/org/gnome",
        "/org//gnome/",
        "/org/../etc/",
        "/org/./gnome/",
        "/org/-evil/",
        "/org/bad;cmd/",
        "/org/bad space/",
        "/org/bad\n/",
    ] {
        assert!(
            validate_dconf_path(bad).is_err(),
            "dconf path should be rejected: {bad:?}"
        );
    }

    for ok in [
        "ubuntu-dock@ubuntu.com",
        "blur-my-shell@aunetx",
        "user-theme@gnome-shell-extensions.gcampax.github.com",
        "app.indicator+1@example.org",
    ] {
        assert!(validate_extension_uuid(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "-h",
        "--disable",
        "no-at-sign",
        "@example.com",
        "local@",
        "a@b@c",
        "a@b..c",
        "a@-b.com",
        "a@b-.com",
        "../evil@example.com",
        "evil@example.com/path",
        "evil@example.com;id",
        "evil name@example.com",
    ] {
        assert!(
            validate_extension_uuid(bad).is_err(),
            "extension UUID should be rejected: {bad:?}"
        );
    }
}

#[test]
fn dconf_dump_round_trips_and_rejects_malformed_stanzas() {
    let fixture = concat!(
        "# comment ignored\n",
        "[/]\n",
        "color-scheme='prefer-dark'\n",
        "enable-animations=true\n",
        "\n",
        "[sub/panel]\n",
        "opacity=0.85\n",
        "items=['a', 'b']\n",
        "custom-cmd='k=v'\n",
    );
    let parsed = parse_dconf_dump(fixture).unwrap();
    assert_eq!(parsed.sections.len(), 2);
    assert_eq!(parsed.key_count(), 5);
    assert_eq!(
        parsed.to_json_values().unwrap(),
        json!({
            "/": {
                "color-scheme": "prefer-dark",
                "enable-animations": true,
            },
            "sub/panel": {
                "opacity": 0.85,
                "items": ["a", "b"],
                "custom-cmd": "k=v",
            },
        })
    );
    let canonical = serialize_dconf_dump(&parsed).unwrap();
    assert_eq!(parse_dconf_dump(&canonical).unwrap(), parsed);

    for bad in [
        "color-scheme='prefer-dark'\n",
        "[unterminated\n",
        "[/]\n[/]\n",
        "[/]\ncolor-scheme='a'\ncolor-scheme='b'\n",
        "[/]\nbadline\n",
        "[/]\nBadKey='a'\n",
        "[/]\ncolor-scheme='unterminated\n",
        "[/org/gnome]\ncolor-scheme='a'\n",
        "[../etc]\ncolor-scheme='a'\n",
    ] {
        assert!(
            parse_dconf_dump(bad).is_err(),
            "expected dconf error for {bad:?}"
        );
    }
}

#[test]
fn gsettings_list_parser_supports_both_formats_and_rejects_mismatched_schema() {
    let entries = parse_gsettings_list(
        "org.gnome.desktop.interface",
        "org.gnome.desktop.interface color-scheme 'prefer-dark'\nclock-format '24h'\n",
    )
    .unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].key, "color-scheme");
    assert_eq!(entries[0].value, json!("prefer-dark"));
    assert_eq!(entries[1].key, "clock-format");
    assert_eq!(entries[1].value, json!("24h"));

    assert!(parse_gsettings_list(
        "org.gnome.desktop.interface",
        "org.gnome.other.schema color-scheme 'dark'\n",
    )
    .is_err());
}

fn sample_display_state_json() -> Value {
    json!({
        "serial": 7,
        "layout_mode": 1,
        "supports_changing_layout_mode": true,
        "monitors": [
            {
                "connector": "eDP-1",
                "vendor": "BOE",
                "product": "0x08B2",
                "serial": "0001",
                "is_builtin": true,
                "display_name": "Built-in display",
                "modes": [
                    {
                        "id": "2880x1800@60",
                        "width": 2880,
                        "height": 1800,
                        "refresh_rate": 60.0,
                        "preferred_scale": 2.0,
                        "supported_scales": [1.0, 1.25, 1.5, 1.75, 2.0],
                        "is_current": true,
                        "is_preferred": true
                    }
                ]
            },
            {
                "connector": "DP-1",
                "vendor": "DEL",
                "product": "U2720Q",
                "serial": "ABC123",
                "is_builtin": false,
                "display_name": "Dell 27",
                "modes": [
                    {
                        "id": "3840x2160@60",
                        "width": 3840,
                        "height": 2160,
                        "refresh_rate": 59.997,
                        "preferred_scale": 1.5,
                        "supported_scales": [1.0, 1.25, 1.5, 2.0],
                        "is_current": true,
                        "is_preferred": true
                    }
                ]
            }
        ],
        "logical_monitors": [
            {
                "x": 0,
                "y": 0,
                "scale": 1.5,
                "transform": 0,
                "primary": true,
                "monitors": ["eDP-1"]
            },
            {
                "x": 1920,
                "y": 0,
                "scale": 1.5,
                "transform": 0,
                "primary": false,
                "monitors": ["DP-1"]
            }
        ]
    })
}

#[test]
fn mutter_display_state_parses_and_plans_monitor_scale() {
    let state = parse_mutter_display_state(&sample_display_state_json()).unwrap();
    assert_eq!(state.serial, 7);
    assert_eq!(state.monitors.len(), 2);
    assert_eq!(state.logical_monitors.len(), 2);

    let temp_plan = plan_mutter_monitor_scale(&state, "DP-1", 2.0, false).unwrap();
    assert!(temp_plan.changed);
    assert_eq!(temp_plan.apply_method, MUTTER_METHOD_TEMPORARY);
    assert_eq!(temp_plan.previous_scale, 1.5);
    assert_eq!(temp_plan.target_scale, 2.0);
    assert_eq!(temp_plan.mode_id, "3840x2160@60");
    assert_eq!(temp_plan.logical_monitors[0].scale, 1.5);
    assert_eq!(temp_plan.logical_monitors[1].scale, 2.0);

    let payload = temp_plan.to_apply_config_json();
    assert_eq!(payload["interface"], "org.gnome.Mutter.DisplayConfig");
    assert_eq!(payload["method"], "ApplyMonitorsConfig");
    assert_eq!(payload["apply_method"], MUTTER_METHOD_TEMPORARY);

    let same_plan = plan_mutter_monitor_scale(&state, "eDP-1", 1.5, true).unwrap();
    assert!(!same_plan.changed);
    assert_eq!(same_plan.apply_method, MUTTER_METHOD_PERSISTENT);

    assert!(plan_mutter_monitor_scale(&state, "DP-1", 1.33, true).is_err());
    assert!(plan_mutter_monitor_scale(&state, "HDMI-9", 1.0, false).is_err());
    assert!(plan_mutter_monitor_scale(&state, "DP-1", f64::NAN, false).is_err());
    assert!(plan_mutter_monitor_scale(&state, "DP-1", -1.0, false).is_err());

    let mut bad = sample_display_state_json();
    bad["logical_monitors"][0]["transform"] = json!(8);
    assert!(parse_mutter_display_state(&bad).is_err());
}

#[test]
fn gnome_applets_run_safely_with_raw_and_dry_run_and_reject_bad_inputs() {
    let dir = tempdir().unwrap();

    let got = call(
        "gsettings.get",
        json!({
            "schema": "org.gnome.desktop.interface",
            "key": "color-scheme",
            "raw": "'prefer-dark'\n",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(got["value"], json!("prefer-dark"));
    assert_eq!(got["dry_run"], json!(false));

    let got_dry = call(
        "gsettings.get",
        json!({
            "schema": "org.gnome.desktop.interface",
            "key": "color-scheme",
            "dry_run": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(got_dry["value"], Value::Null);
    assert_eq!(got_dry["dry_run"], json!(true));

    assert!(call(
        "gsettings.get",
        json!({
            "schema": "-bad",
            "key": "color-scheme",
            "raw": "'prefer-dark'",
        }),
        dir.path(),
    )
    .is_err());

    let set_dry = call(
        "gsettings.set",
        json!({
            "schema": "org.gnome.desktop.interface",
            "key": "color-scheme",
            "value": "'default'",
            "dry_run": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(set_dry["applied"], json!(false));
    assert_eq!(set_dry["value"], json!("default"));

    assert!(call(
        "gsettings.set",
        json!({
            "schema": "org.gnome.desktop.interface",
            "key": "color-scheme",
            "value": "nothing",
            "dry_run": true,
        }),
        dir.path(),
    )
    .is_err());

    let reset_dry = call(
        "gsettings.reset",
        json!({
            "schema": "org.gnome.desktop.interface",
            "key": "color-scheme",
            "dry_run": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(reset_dry["applied"], json!(false));

    let listed = call(
        "gsettings.list",
        json!({
            "schema": "org.gnome.desktop.interface",
            "raw": "org.gnome.desktop.interface color-scheme 'prefer-dark'\n",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(listed["count"], json!(1));

    let dumped = call(
        "dconf.dump",
        json!({
            "path": "/org/gnome/desktop/interface/",
            "raw": "[/]\ncolor-scheme='prefer-dark'\n",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        dumped["sections"]["/"]["color-scheme"],
        json!("prefer-dark")
    );

    let loaded = call(
        "dconf.load",
        json!({
            "path": "/org/gnome/desktop/interface/",
            "data": "[/]\ncolor-scheme = 'prefer-dark'\n",
            "dry_run": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(loaded["applied"], json!(false));
    assert_eq!(
        loaded["canonical"],
        json!("[/]\ncolor-scheme='prefer-dark'\n")
    );
    assert_eq!(loaded["section_count"], json!(1));
    assert_eq!(loaded["key_count"], json!(1));

    let ext_list = call(
        "gnome.extensions",
        json!({
            "action": "list",
            "raw": "ubuntu-dock@ubuntu.com\nblur-my-shell@aunetx\n",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        ext_list["extensions"],
        json!(["ubuntu-dock@ubuntu.com", "blur-my-shell@aunetx"])
    );

    let ext_enable = call(
        "gnome.extensions",
        json!({
            "action": "enable",
            "uuid": "ubuntu-dock@ubuntu.com",
            "dry_run": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(ext_enable["applied"], json!(false));
    assert_eq!(
        ext_enable["argv"],
        json!(["gnome-extensions", "enable", "ubuntu-dock@ubuntu.com"])
    );

    let ext_disable = call(
        "gnome.extensions",
        json!({
            "action": "disable",
            "uuid": "ubuntu-dock@ubuntu.com",
            "dry_run": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(ext_disable["applied"], json!(false));
    assert_eq!(
        ext_disable["argv"],
        json!(["gnome-extensions", "disable", "ubuntu-dock@ubuntu.com"])
    );

    assert!(call(
        "gnome.extensions",
        json!({ "action": "enable", "dry_run": true }),
        dir.path(),
    )
    .is_err());
    assert!(call(
        "gnome.extensions",
        json!({
            "action": "list",
            "uuid": "ubuntu-dock@ubuntu.com",
            "dry_run": true,
        }),
        dir.path(),
    )
    .is_err());
    assert!(call(
        "gnome.extensions",
        json!({
            "action": "enable",
            "uuid": "bad uuid",
            "dry_run": true,
        }),
        dir.path(),
    )
    .is_err());
    assert!(call(
        "gnome.extensions",
        json!({
            "action": "remove",
            "uuid": "ubuntu-dock@ubuntu.com",
            "dry_run": true,
        }),
        dir.path(),
    )
    .is_err());
}

#[test]
fn all_seven_gnome_manifests_validate_and_examples_execute() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let names = [
        "core.gsettings_get.json",
        "core.gsettings_set.json",
        "core.gsettings_reset.json",
        "core.gsettings_list.json",
        "core.dconf_dump.json",
        "core.dconf_load.json",
        "core.gnome_extensions.json",
    ];
    let sources: Vec<String> = names
        .iter()
        .map(|file| fs::read_to_string(manifest_dir.join(file)).unwrap())
        .collect();
    let registry = Registry::from_sources(&sources).expect("all 7 GNOME manifests must validate");
    let manifests = registry.manifests().unwrap();
    assert_eq!(manifests.len(), 7);

    for (file, src) in names.iter().zip(sources.iter()) {
        let doc: Value = serde_json::from_str(src).unwrap();
        assert_eq!(doc["binary"], "@execute-applet", "{file}");
        assert_eq!(doc["contract"]["backend"], "in_process", "{file}");
        assert!(
            doc["phrases"].as_array().is_some_and(|p| !p.is_empty()),
            "{file} missing phrases"
        );

        let params = doc["parameters"].as_object().unwrap();
        let inputs = doc["contract"]["ports"]["inputs"].as_object().unwrap();
        assert_eq!(params.len(), inputs.len(), "{file} param/input count");
        for (name, param) in params {
            let ptype = param["type"].as_str().unwrap();
            assert_ne!(ptype, "text", "{file}.{name} must use string, not text");
            assert!(
                param["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "{file}.{name} missing description"
            );
            assert!(
                inputs.contains_key(name),
                "{file} missing input port {name}"
            );
        }

        let mut output_schema = doc["contract"]["output"].clone();
        if let Some(obj) = output_schema.as_object_mut() {
            obj.remove("encoding");
        }
        assert_eq!(
            output_schema, doc["contract"]["ports"]["outputs"]["value"]["schema"],
            "{file} output schema mismatch"
        );
    }

    for manifest in manifests {
        assert_eq!(manifest.execution_backend(), AppletBackend::InProcess);
        let contract = manifest.execution_contract().unwrap();
        for effect in &contract.effects {
            assert_ne!(
                effect_category(effect),
                "undeclared",
                "{}: effect {effect:?} must be placed in EXPLICIT_EFFECTS",
                manifest.name
            );
        }
        assert_eq!(manifest.examples.len(), 1, "{}", manifest.name);
        let example = &manifest.examples[0];
        let parsed = flow::parser::parse(&example.program)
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
        let temp = tempdir().unwrap();
        let actual = execute_in_cwd(&invocation.operation, &args, b"", temp.path()).unwrap();
        assert_eq!(actual, example.expected_output, "{}", manifest.name);
    }
}
