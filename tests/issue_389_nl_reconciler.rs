//! Integration tests for GitHub issue #389: natural-language intent to a
//! schema-validated partial desired state, protected-field enforcement,
//! confidence gating, preview-before-apply confirmation fingerprints, and
//! end-to-end systemd unit partial reconciliation.

use flow::contracts::reconcile::{
    preview_systemd_unit, reconcile_systemd_unit, state_digest, synthesize_partial_desired_state,
    systemd_desired_from_partial_json, systemd_unit_state_schema, Operations, Outcome,
    PartialDesiredState, Phase, SynthesisStatus, SystemdUnitState,
};
use flow::contracts::{OutputType, StringPattern, ValueSchema};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;

fn text_schema(enum_values: Option<&[&str]>, nonempty: bool) -> ValueSchema {
    ValueSchema {
        kind: OutputType::Text,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty,
        nullable: false,
        items: None,
        min_items: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        enum_values: enum_values.map(|values| values.iter().map(|s| (*s).to_owned()).collect()),
        single_line: true,
        minimum: None,
        pattern: None,
    }
}

fn int_schema(min: Option<i64>) -> ValueSchema {
    ValueSchema {
        kind: OutputType::Integer,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        nullable: false,
        items: None,
        min_items: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        enum_values: None,
        single_line: false,
        minimum: min.map(serde_json::Number::from),
        pattern: None,
    }
}

fn bool_schema() -> ValueSchema {
    ValueSchema {
        kind: OutputType::Boolean,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        nullable: false,
        items: None,
        min_items: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    }
}

fn list_schema(item: ValueSchema, min_items: Option<usize>) -> ValueSchema {
    ValueSchema {
        kind: OutputType::List,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        nullable: false,
        items: Some(Box::new(item)),
        min_items,
        fields: BTreeMap::new(),
        required: Vec::new(),
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    }
}

fn record_schema(fields: BTreeMap<String, ValueSchema>, required: Vec<&str>) -> ValueSchema {
    ValueSchema {
        kind: OutputType::Record,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        nullable: false,
        items: None,
        min_items: None,
        fields,
        required: required.into_iter().map(str::to_owned).collect(),
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    }
}

fn desktop_schema() -> ValueSchema {
    let mut external_fields = BTreeMap::new();
    external_fields.insert("enabled".to_owned(), bool_schema());
    external_fields.insert(
        "mode".to_owned(),
        text_schema(Some(&["1920x1080", "2560x1440", "3840x2160"]), true),
    );
    external_fields.insert(
        "position".to_owned(),
        text_schema(Some(&["left", "right", "above", "below"]), true),
    );
    let external = record_schema(external_fields, vec!["enabled", "mode"]);

    let mut laptop_fields = BTreeMap::new();
    laptop_fields.insert("enabled".to_owned(), bool_schema());
    laptop_fields.insert("brightness".to_owned(), int_schema(Some(0)));
    let laptop = record_schema(laptop_fields, vec!["enabled"]);

    let mut accent = text_schema(None, true);
    accent.pattern = Some(StringPattern::HexColorOptionalHash);

    let mut fields = BTreeMap::new();
    fields.insert("external".to_owned(), external);
    fields.insert("laptop".to_owned(), laptop);
    fields.insert("accent".to_owned(), accent);
    fields.insert(
        "theme".to_owned(),
        text_schema(Some(&["dark", "light"]), true),
    );
    fields.insert(
        "pinned_apps".to_owned(),
        list_schema(text_schema(None, true), Some(1)),
    );

    record_schema(fields, vec!["external", "laptop", "theme"])
}

fn base_desktop_state() -> Value {
    json!({
        "external": {
            "enabled": true,
            "mode": "1920x1080",
            "position": "left",
            "serial": "EXT-42"
        },
        "laptop": {
            "enabled": true,
            "brightness": 80
        },
        "theme": "dark",
        "accent": "#112233",
        "pinned_apps": ["terminal", "browser"],
        "unmanaged_host_note": "preserve-me"
    })
}

fn apply_object_diff(state: &mut Value, diff: &Value) {
    match (state, diff) {
        (Value::Object(state_map), Value::Object(diff_map)) => {
            for (key, value) in diff_map {
                apply_object_diff(state_map.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (state, diff) => *state = diff.clone(),
    }
}

#[test]
fn partial_merge_preserves_omitted_fields_and_tracks_managed_keys() {
    let schema = desktop_schema();
    let current = base_desktop_state();
    let patch = json!({
        "external": {
            "mode": "2560x1440",
            "position": "right"
        },
        "laptop": {
            "enabled": false
        }
    });

    let merged =
        PartialDesiredState::merge(&current, &patch, &schema, &["sudoers", "boot", "auth"])
            .expect("valid partial patch should merge cleanly");

    assert_eq!(
        merged.managed_keys,
        vec!["external.mode", "external.position", "laptop.enabled"]
    );
    // Patched fields updated.
    assert_eq!(merged.desired["external"]["mode"], "2560x1440");
    assert_eq!(merged.desired["external"]["position"], "right");
    assert_eq!(merged.desired["laptop"]["enabled"], false);
    // Omitted declared AND unmanaged fields preserved untouched.
    assert_eq!(merged.desired["external"]["enabled"], true);
    assert_eq!(merged.desired["external"]["serial"], "EXT-42");
    assert_eq!(merged.desired["laptop"]["brightness"], 80);
    assert_eq!(merged.desired["theme"], "dark");
    assert_eq!(merged.desired["accent"], "#112233");
    assert_eq!(
        merged.desired["pinned_apps"],
        json!(["terminal", "browser"])
    );
    assert_eq!(merged.desired["unmanaged_host_note"], "preserve-me");
}

#[test]
fn rejects_unknown_fields_type_mismatches_enum_range_and_pattern_violations() {
    let schema = desktop_schema();
    let current = base_desktop_state();
    let protected = ["sudoers", "boot", "auth"];

    let cases = [
        (
            "unknown top-level field",
            json!({"hdmi_9": {"enabled": true}}),
        ),
        (
            "unknown nested field",
            json!({"external": {"refresh_hz": 240}}),
        ),
        ("enum violation", json!({"external": {"mode": "9999x9999"}})),
        ("type mismatch bool", json!({"laptop": {"enabled": "no"}})),
        ("type mismatch object", json!({"external": "not-an-object"})),
        (
            "out-of-range minimum",
            json!({"laptop": {"brightness": -10}}),
        ),
        ("pattern violation", json!({"accent": "not-a-hex-color"})),
        ("list min_items violation", json!({"pinned_apps": []})),
        ("non-object patch", json!(["theme", "light"])),
    ];

    for (label, bad_patch) in cases {
        let plan =
            synthesize_partial_desired_state(&current, &bad_patch, &schema, &protected, 0.95, 0.8);
        assert_eq!(
            plan.status,
            SynthesisStatus::Rejected,
            "case {label} should be rejected, got {plan:?}"
        );
        assert!(plan.partial.is_none(), "case {label} must not emit partial");
        assert!(plan.preview.is_none(), "case {label} must not emit preview");
        assert!(
            !plan.errors.is_empty(),
            "case {label} should explain rejection"
        );
        assert!(!plan.can_apply(None));
    }
}

#[test]
fn rejects_protected_fields_at_top_level_and_nested() {
    let schema = desktop_schema();
    let current = base_desktop_state();
    let protected = ["sudoers", "boot", "auth"];

    for (label, patch) in [
        ("sudoers", json!({"sudoers": "ALL=(ALL) NOPASSWD:ALL"})),
        ("boot", json!({"boot": {"cmdline": "init=/bin/sh"}})),
        ("auth", json!({"auth": {"passwordless": true}})),
        (
            "nested auth",
            json!({"external": {"auth": {"token": "evil"}}}),
        ),
    ] {
        let plan =
            synthesize_partial_desired_state(&current, &patch, &schema, &protected, 0.99, 0.5);
        assert_eq!(
            plan.status,
            SynthesisStatus::Rejected,
            "protected case {label} should be rejected"
        );
        assert!(
            plan.errors
                .iter()
                .any(|err| err.contains("protected field")),
            "expected protected-field diagnostic for {label}, got {:?}",
            plan.errors
        );
        assert!(plan.partial.is_none());
        assert!(plan.preview.is_none());
    }
}

#[test]
fn enforces_minimum_confidence_threshold_and_bounds() {
    let schema = desktop_schema();
    let current = base_desktop_state();
    let patch = json!({"theme": "light"});

    // Below threshold: refuses to synthesize, requires confirmation.
    let low = synthesize_partial_desired_state(&current, &patch, &schema, &["sudoers"], 0.62, 0.80);
    assert_eq!(low.status, SynthesisStatus::NeedsConfirmation);
    assert!(low.requires_confirmation);
    assert!(low.partial.is_none());
    assert!(low.preview.is_none());
    assert!(low.confirmation_fingerprint.is_none());
    assert!(!low.can_apply(None));
    assert!(low.errors[0].contains("below minimum threshold"));

    // Apply refuses when below confidence threshold.
    let apply_called = RefCell::new(false);
    let outcome = low.apply_if_confirmed(
        None,
        Operations {
            observe: Box::new(|| Ok(current.clone())),
            diff: None,
            apply: Box::new(|_| {
                *apply_called.borrow_mut() = true;
                Ok(())
            }),
            verify: None,
        },
    );
    assert!(matches!(
        outcome,
        Outcome::Failed {
            phase: Phase::Diff,
            ..
        }
    ));
    assert!(!*apply_called.borrow());

    // Non-finite or out-of-range confidence values are rejected outright.
    for (bad_conf, bad_min) in [
        (f64::NAN, 0.8),
        (f64::INFINITY, 0.8),
        (-0.1, 0.8),
        (1.2, 0.8),
        (0.9, 1.5),
    ] {
        let invalid = synthesize_partial_desired_state(
            &current,
            &patch,
            &schema,
            &["sudoers"],
            bad_conf,
            bad_min,
        );
        assert_eq!(invalid.status, SynthesisStatus::Rejected);
    }

    // Exactly at threshold with no change: Ready without confirmation.
    let noop = synthesize_partial_desired_state(
        &current,
        &json!({"theme": "dark"}),
        &schema,
        &["sudoers"],
        0.80,
        0.80,
    );
    assert_eq!(noop.status, SynthesisStatus::Ready);
    assert!(!noop.requires_confirmation);
    let noop_preview = noop.preview.as_ref().unwrap();
    assert!(!noop_preview.would_change);
    assert!(noop_preview.verification_passed);
    assert!(noop_preview.diff.is_null());
    assert_eq!(noop_preview.current_digest, noop_preview.desired_digest);
}

#[test]
fn preview_before_apply_requires_matching_fingerprint_and_rejects_stale_observation() {
    let schema = desktop_schema();
    let initial = base_desktop_state();
    let patch = json!({"theme": "light", "laptop": {"brightness": 40}});

    let plan =
        synthesize_partial_desired_state(&initial, &patch, &schema, &["sudoers"], 0.94, 0.80);
    assert_eq!(plan.status, SynthesisStatus::NeedsConfirmation);
    assert!(plan.requires_confirmation);

    let preview = plan.preview.as_ref().expect("preview must exist");
    assert!(preview.would_change);
    assert!(!preview.verification_passed);
    assert_eq!(preview.current_digest, state_digest(&initial));
    assert_ne!(preview.current_digest, preview.desired_digest);
    assert_eq!(
        preview.diff,
        json!({"laptop": {"brightness": 40}, "theme": "light"})
    );

    let fp = plan
        .confirmation_fingerprint
        .as_deref()
        .expect("changing plan must include fingerprint");

    // 1. Missing or wrong fingerprint never invokes apply.
    let live_state = RefCell::new(initial.clone());
    let applied = RefCell::new(0usize);
    for candidate in [None, Some("0000deadbeef")] {
        assert!(!plan.can_apply(candidate));
        let outcome = plan.apply_if_confirmed(
            candidate,
            Operations {
                observe: Box::new(|| Ok(live_state.borrow().clone())),
                diff: None,
                apply: Box::new(|_| {
                    *applied.borrow_mut() += 1;
                    Ok(())
                }),
                verify: None,
            },
        );
        assert!(matches!(
            outcome,
            Outcome::Failed {
                phase: Phase::Diff,
                ..
            }
        ));
    }
    assert_eq!(*applied.borrow(), 0);

    // 2. Changed observation between preview and confirm invalidates fingerprint.
    let mut drifted = initial.clone();
    drifted["laptop"]["brightness"] = json!(55);
    let stale_outcome = plan.apply_if_confirmed(
        Some(fp),
        Operations {
            observe: Box::new(|| Ok(drifted.clone())),
            diff: None,
            apply: Box::new(|_| {
                *applied.borrow_mut() += 1;
                Ok(())
            }),
            verify: None,
        },
    );
    assert!(matches!(
        stale_outcome,
        Outcome::Failed {
            phase: Phase::Observe,
            ..
        }
    ));
    assert_eq!(*applied.borrow(), 0);

    // 3. Matching fingerprint and unchanged observation applies only managed diff.
    let seen_diffs = RefCell::new(Vec::<Value>::new());
    let ok_outcome = plan.apply_if_confirmed(
        Some(fp),
        Operations {
            observe: Box::new(|| Ok(live_state.borrow().clone())),
            diff: None,
            apply: Box::new(|diff| {
                seen_diffs.borrow_mut().push(diff.clone());
                apply_object_diff(&mut live_state.borrow_mut(), diff);
                Ok(())
            }),
            verify: None,
        },
    );
    assert!(
        matches!(ok_outcome, Outcome::Changed { .. }),
        "expected Changed, got {ok_outcome:?}"
    );
    assert_eq!(
        *seen_diffs.borrow(),
        vec![json!({"laptop": {"brightness": 40}, "theme": "light"})]
    );
    // Unmanaged and omitted keys remained intact after apply.
    assert_eq!(live_state.borrow()["external"]["serial"], "EXT-42");
    assert_eq!(live_state.borrow()["unmanaged_host_note"], "preserve-me");
    assert_eq!(live_state.borrow()["laptop"]["enabled"], true);
}

#[test]
fn empty_patch_and_missing_required_field_in_current_state() {
    let schema = desktop_schema();
    let current = base_desktop_state();

    let empty = synthesize_partial_desired_state(&current, &json!({}), &schema, &[], 0.99, 0.5);
    assert_eq!(empty.status, SynthesisStatus::Ready);
    assert!(!empty.requires_confirmation);
    assert!(empty.partial.as_ref().unwrap().managed_keys.is_empty());
    assert_eq!(empty.partial.as_ref().unwrap().desired, current);

    // Current state missing required "theme" causes merged desired validation to reject.
    let incomplete = json!({
        "external": {"enabled": true, "mode": "1920x1080"},
        "laptop": {"enabled": true}
    });
    let rejected = synthesize_partial_desired_state(
        &incomplete,
        &json!({"laptop": {"brightness": 50}}),
        &schema,
        &[],
        0.99,
        0.5,
    );
    assert_eq!(rejected.status, SynthesisStatus::Rejected);
    assert!(rejected.errors[0].contains("missing required field"));
}

#[test]
fn systemd_partial_intent_end_to_end_validate_preview_and_reconcile() {
    let state = RefCell::new(SystemdUnitState {
        unit: "demo.service".to_owned(),
        enabled: "disabled".to_owned(),
        active: "inactive".to_owned(),
    });

    // Reject unknown field, invalid enum, unit retarget, and protected field.
    let schema = systemd_unit_state_schema();
    assert!(schema.validate().is_ok());
    assert!(systemd_desired_from_partial_json(
        &state.borrow(),
        &json!({"active": "active", "restart_policy": "always"}),
        &[]
    )
    .is_err());
    assert!(systemd_desired_from_partial_json(
        &state.borrow(),
        &json!({"enabled": "super-enabled"}),
        &[]
    )
    .is_err());
    assert!(systemd_desired_from_partial_json(
        &state.borrow(),
        &json!({"unit": "other.service", "active": "active"}),
        &[]
    )
    .is_err());
    assert!(systemd_desired_from_partial_json(
        &state.borrow(),
        &json!({"enabled": "masked"}),
        &["enabled"]
    )
    .is_err());

    // Partial intent: start the unit without changing its enablement.
    let desired = systemd_desired_from_partial_json(
        &state.borrow(),
        &json!({"active": "active"}),
        &["enabled"],
    )
    .expect("valid partial systemd intent should convert");
    assert_eq!(desired.unit, "demo.service");
    assert_eq!(desired.active.as_deref(), Some("active"));
    assert_eq!(desired.enabled, None);

    // Preview reports only `start`, leaving `enabled` unmanaged and state untouched.
    let preview = preview_systemd_unit(&desired, || Ok(state.borrow().clone())).unwrap();
    assert!(preview.would_change);
    assert!(!preview.verification_passed);
    assert_eq!(preview.diff["actions"], json!(["start"]));
    assert_eq!(state.borrow().active, "inactive");
    assert_eq!(state.borrow().enabled, "disabled");

    // Reconcile applies only `start` and verifies convergence.
    let applied = RefCell::new(Vec::<Vec<String>>::new());
    let first = reconcile_systemd_unit(
        &desired,
        || Ok(state.borrow().clone()),
        |_unit, actions| {
            applied.borrow_mut().push(actions.to_vec());
            let mut s = state.borrow_mut();
            for action in actions {
                match action.as_str() {
                    "enable" => s.enabled = "enabled".to_owned(),
                    "disable" => s.enabled = "disabled".to_owned(),
                    "mask" => s.enabled = "masked".to_owned(),
                    "start" => s.active = "active".to_owned(),
                    "stop" => s.active = "inactive".to_owned(),
                    _ => {}
                }
            }
            Ok(())
        },
    );
    assert!(matches!(first, Outcome::Changed { .. }), "{first:?}");
    assert_eq!(*applied.borrow(), vec![vec!["start"]]);
    assert_eq!(state.borrow().active, "active");
    // Omitted field remained untouched.
    assert_eq!(state.borrow().enabled, "disabled");

    // Second run is idempotent and applies nothing.
    let second = reconcile_systemd_unit(
        &desired,
        || Ok(state.borrow().clone()),
        |_unit, _actions| panic!("apply must not run once converged"),
    );
    assert!(matches!(second, Outcome::Unchanged { .. }), "{second:?}");
}
